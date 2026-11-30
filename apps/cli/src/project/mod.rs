// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

mod analysis;
mod defaults;
mod layout;
mod plates;

use crate::{
    Command, Error, Options, geometry,
    output::{OutputDirectory, OutputFile},
    set_once,
};
use spiling_contracts::appearance::{
    AppearanceReport, AppearanceReportRecord, AppearanceTarget, SearchLimits,
};
use spiling_contracts::library::{LibraryMutation, LibraryWrite, LibraryWriteReceipt};
use spiling_contracts::optical::{
    MAX_OPTICAL_REQUEST_BYTES, OpticalReport, OpticalReportRecord, OpticalRequest, OpticalSelection,
};
use spiling_contracts::process::{
    MAX_PROCESS_DOCUMENT_BYTES, ProcessEdit, ProcessInterfacePermission, ProcessSelector,
    ProcessValue,
};
use spiling_contracts::surface::{
    ImageReliefParameters, MAX_SURFACE_DOCUMENT_BYTES, SurfaceFinish, SurfaceLayerId, SurfaceScope,
    SurfaceScopeKind,
};
use spiling_contracts::{ArtifactView, geometry::*, manufacturing::*, project::*};
use spiling_engine_client::EngineClient;
use std::{env, ffi::OsString, fs::File, io::Read, path::PathBuf, sync::Arc};

#[derive(Debug)]
pub struct BuildEnvelopeExceeded {
    pub placed_bounds_mm: spiling_contracts::geometry::AabbMm,
    pub build_envelope: spiling_contracts::geometry::AabbMm,
}

impl std::fmt::Display for BuildEnvelopeExceeded {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the placed group exceeds the printer build envelope")
    }
}

impl std::error::Error for BuildEnvelopeExceeded {}

/// A failed checkpoint with freshly observed engine state, not an assumed rollback.
#[derive(Debug)]
pub struct SaveFailure {
    pub error: Error,
    pub project: ProjectInfo,
}
impl std::fmt::Display for SaveFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.error, formatter)
    }
}
impl std::error::Error for SaveFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.error.as_ref())
    }
}
/// A recoverable manufacturing failure with authoritative status before child cleanup.
#[derive(Debug)]
pub struct ManufacturingFailure {
    pub error: Error,
    pub project: ProjectInfo,
    pub manufacturing: serde_json::Value,
}
impl std::fmt::Display for ManufacturingFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.error, formatter)
    }
}
impl std::error::Error for ManufacturingFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.error.as_ref())
    }
}

pub struct Workflow {
    mode: String,
    path: NativePath,
    read_only: bool,
    operations: Vec<Operation>,
    inspections: Vec<(OccurrenceId, FaceId)>,
}
enum OpticalChoice {
    Requested,
    Best,
    Candidate(u32),
}
#[derive(Debug, Default, Clone)]
pub(crate) struct RecipePhysicsPatch {
    pub wall_order: Option<WallOrderPolicy>,
    pub scarf_seam: Option<ScarfSeamPolicy>,
    pub ironing: Option<Option<IroningPolicy>>,
    pub monotonic_top: Option<bool>,
    pub one_wall_top: Option<bool>,
    pub uniform_outer_sheen: Option<bool>,
    pub elephant_foot_mm: Option<f64>,
    pub hole_compensation_mm: Option<f64>,
    pub xy_scale_factor: Option<f64>,
    pub z_scale_factor: Option<f64>,
    pub avoid_crossing_walls: Option<bool>,
    pub brim: Option<Option<BrimPolicy>>,
    pub skirt: Option<Option<SkirtPolicy>>,
}

fn parse_cli_lan_host_port(
    raw: &str,
    default_http_port: u16,
) -> Result<(String, u16, bool), Error> {
    let trimmed = raw.trim().trim_end_matches('/');
    let (use_tls, rest, default_port) = if let Some(r) = trimmed.strip_prefix("https://") {
        (true, r, 443u16)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        (false, r, default_http_port)
    } else {
        (false, trimmed, default_http_port)
    };
    let authority = rest.split('/').next().unwrap_or(rest).trim();
    if let Some(after_bracket) = authority.strip_prefix('[')
        && let Some((ipv6, tail)) = after_bracket.split_once(']')
    {
        let port = if let Some(p) = tail.strip_prefix(':') {
            p.parse::<u16>()?
        } else if tail.is_empty() {
            default_port
        } else {
            return Err(format!("invalid IPv6 endpoint {raw:?}").into());
        };
        return Ok((ipv6.to_owned(), port, use_tls));
    }
    if authority.matches(':').count() == 1
        && let Some((h, p)) = authority.rsplit_once(':')
    {
        return Ok((h.to_owned(), p.parse::<u16>()?, use_tls));
    }
    Ok((authority.to_owned(), default_port, use_tls))
}

fn parse_on_off(value: &str, flag: &str) -> Result<bool, Error> {
    match value {
        "on" | "true" | "1" => Ok(true),
        "off" | "false" | "0" => Ok(false),
        other => Err(format!("{flag} expects on|off, not {other:?}").into()),
    }
}

#[expect(
    clippy::large_enum_variant,
    reason = "Bounded ordered controls retain complete recipe operands inline without per-operation boxing"
)]
enum Operation {
    Analysis(analysis::Action),
    Plate(plates::Action),
    StockMatch(spiling_contracts::stock::StockQuery),
    StockKeepPair(usize, String),
    StockKeepSingle(usize),
    StockStudy,
    StorageMaintenance(StorageMaintenanceAction, Option<NativePath>),
    AppearancePalette(NativePath),
    AppearanceTarget(AppearanceTarget),
    AppearanceLimits(SearchLimits),
    AppearanceCompare,
    AppearanceAccept(Option<String>),
    AppearanceReport,
    OpticalStudy(OpticalRequest),
    OpticalCompare,
    OpticalAccept(Option<OpticalChoice>),
    OpticalReport,
    ApplyOptical(u16, [OpticalMaterialBinding; 2]),
    Import(NativePath, ModelImportOptions),
    ReloadDefinition {
        definition_id: Option<DefinitionId>,
        source: NativePath,
        options: ModelImportOptions,
        preview_only: bool,
        confirm_ambiguous: bool,
    },
    Add(DefinitionId, RigidPoseMm),
    Pose(OccurrenceId, RigidPoseMm),
    /// The engine's one placement rule: the named part, or every part of
    /// the plate as one rigid group; `(center_xy, auto_orient)`.
    PlaceOnBed(Option<OccurrenceId>, bool, bool),
    LayFlatFace(OccurrenceId, FaceId),
    OrientGoal(OccurrenceId, OrientationGoal, Option<[f64; 3]>),
    ProposeOrientations(OccurrenceId, Option<[f64; 3]>),
    PrepareLayout(LayoutRequest),
    ApplyLayout,
    Remove(OccurrenceId),
    SurfaceFinish(OccurrenceId, FaceId, SurfaceScopeKind, SurfaceFinish),
    SurfaceImage(
        OccurrenceId,
        FaceId,
        SurfaceScopeKind,
        NativePath,
        ImageReliefParameters,
    ),
    ExportSurfaceImage(SourceHash),
    RemoveSurfaceFinish(SurfaceLayerId),
    SurfaceFinishEnabled(SurfaceLayerId, bool),
    ProcessSet(OccurrenceId, SurfaceScopeKind, ProcessValue),
    ProcessSetBox {
        occurrence: OccurrenceId,
        scope: SurfaceScopeKind,
        min: [f64; 3],
        max: [f64; 3],
        fraction: f64,
        interface: Option<ProcessInterfacePermission>,
    },
    ProcessReset(OccurrenceId, SurfaceScopeKind),
    ProcessEdit(ProcessEdit),
    ProcessResolve(OccurrenceId),
    InteriorPolicy(InteriorToolPolicyEdit),
    CheckInteriorDefault,
    Intent(Arc<ManufacturingIntent>),
    Infill(Option<SparseInfillPolicy>, Option<f64>),
    RecipePhysics(RecipePhysicsPatch),
    AddFaceRule(SemanticFaceRule),
    ClearFaceRules(Option<OccurrenceId>),
    AddLayerPause(LayerPause),
    ClearLayerPauses,
    SetCustomStartGcode(String),
    SetCustomEndGcode(String),
    ClearCustomGcode,
    SetFilamentCostPerKg(Option<f64>),
    AmsOccurrenceSlot(OccurrenceId, u8),
    SupportTuning {
        build_plate_only: Option<bool>,
        overhang_threshold_deg: Option<f64>,
    },
    EvaluateAlternative(Arc<ManufacturingIntent>),
    EvaluateOption(SourceHash),
    ListOptions,
    GetOption(SourceHash),
    KeepOption(String),
    RemoveOption(SourceHash),
    ApplyOption(SourceHash),
    Hardware(Option<Arc<spiling_contracts::hardware::ProjectHardwareCapture>>),
    /// A shipped setup or My hardware machine by name.
    Printer(String),
    /// Default intent from the project printer; quality/supports/interface/priority are filled after parsing.
    /// Supports `None` uses the chosen printer's default (shared rule).
    Defaults(
        String,
        QualityPreset,
        Option<SupportChoice>,
        Option<String>,
        PrintPriority,
    ),
    ListPrinters,
    ListMaterials,
    LocalHardware(String, String, String),
    MaterialProfile(Option<String>, Box<MaterialProfileSelection>),
    LibraryLocation(NativePath),
    UseLibraryFilament(String),
    ProjectMaterials,
    ProjectRecipes,
    RecipeImport(spiling_contracts::library::RecipeTransfer),
    RecipeUse(String),
    RecipeStudy(String, spiling_contracts::library::RecipeStudyContext),
    RecipeSave(String),
    RecipeInspect(String),
    RecipeCapture(String, Vec<spiling_contracts::library::RecipeIngredient>),
    ProjectMaterialProfile(String, String, String, MaterialToolSetup),
    MaterialReview(Box<MaterialReviewRequest>),
    MaterialSearch(String),
    MaterialPage(u32),
    MaterialSelect(String, String),
    Preflight,
    Compile,
    Verify,
    ExportManufacturing,
    SendToPrinter {
        target: spiling_contracts::native::PrinterDeliveryTarget,
        filename: String,
        timeout_seconds: u32,
    },
    VerifyAndExportManufacturing,
    ExportReplay,
    Undo,
    Redo,
    Save(Option<NativePath>),
}
fn text(args: &mut impl Iterator<Item = OsString>, name: &str) -> Result<String, Error> {
    args.next()
        .ok_or_else(|| format!("{name} requires a value"))?
        .into_string()
        .map_err(|_| format!("{name} requires UTF-8").into())
}
fn path(args: &mut impl Iterator<Item = OsString>, name: &str) -> Result<NativePath, Error> {
    let value = args
        .next()
        .ok_or_else(|| format!("{name} requires a native path"))?;
    Ok(NativePath::from_os_str(&value)?)
}
fn intent(args: &mut impl Iterator<Item = OsString>) -> Result<ManufacturingIntent, Error> {
    let path = args.next().ok_or("--intent requires a native JSON path")?;
    NativePath::from_os_str(&path)?;
    let mut bytes = Vec::new();
    File::open(PathBuf::from(path))?
        .take(u64::from(MAX_INTENT_JSON_BYTES) + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_INTENT_JSON_BYTES as usize {
        return Err("manufacturing intent exceeds the u32 staged-transfer width".into());
    }
    // The service owns specification validation; this is only bounded inert decoding.
    Ok(serde_json::from_slice(&bytes)?)
}

fn load_custom_gcode_arg(spec: &str) -> Result<String, Error> {
    let text = if let Some(path) = spec.strip_prefix('@') {
        let bytes = std::fs::read(path)
            .map_err(|e| format!("could not read custom G-code file {path:?}: {e}"))?;
        if bytes.len() > 32 * 1024 {
            return Err("custom G-code file exceeds 32 KiB limit".into());
        }
        String::from_utf8(bytes)
            .map_err(|_| format!("custom G-code file {path:?} must be valid UTF-8/ASCII"))?
    } else {
        spec.replace("\\n", "\n")
    };
    spiling_contracts::manufacturing::parse_custom_gcode_lines(&text)?;
    Ok(text)
}

fn parse_layer_pause(spec: &str, kind: LayerPauseKind) -> Result<LayerPause, Error> {
    let (layer_raw, message) = match spec.split_once(':') {
        Some((layer, msg)) => {
            let trimmed = msg.trim();
            (layer, (!trimmed.is_empty()).then(|| trimmed.to_owned()))
        }
        None => (spec, None),
    };
    let layer_index: u32 = layer_raw.parse().map_err(|_| {
        format!(
            "invalid layer pause {spec:?}: expected <layer_index>[:<ascii message>] with layer_index >= 1"
        )
    })?;
    let pause = LayerPause {
        layer_index,
        kind,
        message,
    };
    pause.validate()?;
    Ok(pause)
}

fn parse_face_rule(spec: &str) -> Result<SemanticFaceRule, Error> {
    let (occ_raw, rest) = spec
        .split_once(':')
        .ok_or("--face-rule expects <occurrence_id>:<face_id>:<rule>")?;
    let (face_raw, kind_raw) = rest
        .rsplit_once(':')
        .ok_or("--face-rule expects <occurrence_id>:<face_id>:<rule>")?;
    let occurrence_id = OccurrenceId::new(occ_raw.parse()?)?;
    let face_id = FaceId::parse(face_raw)?;
    let kind = match kind_raw {
        "cosmetic" | "cosmetic-no-seam" => FaceRuleKind::CosmeticNoSeam,
        "bore-clearance" => FaceRuleKind::BoreFit {
            class: BoreFitClass::Clearance,
        },
        "bore-heatset" => FaceRuleKind::BoreFit {
            class: BoreFitClass::HeatSetInsert,
        },
        "bore-press" => FaceRuleKind::BoreFit {
            class: BoreFitClass::PressFit,
        },
        "support-free" => FaceRuleKind::SupportFree,
        "iron-top" => FaceRuleKind::IronTop,
        other => {
            if let Some(val) = other.strip_prefix("bore-offset=") {
                FaceRuleKind::BoreFit {
                    class: BoreFitClass::ExactOffset {
                        radial_mm: val.parse()?,
                    },
                }
            } else if let Some(val) = other.strip_prefix("reinforce=") {
                FaceRuleKind::Reinforce {
                    extra_perimeters: val.parse()?,
                }
            } else {
                return Err(format!(
                    "--face-rule kind must be cosmetic, bore-clearance, bore-heatset, bore-press, bore-offset=<mm>, support-free, iron-top, or reinforce=<1..6>, not {other:?}"
                )
                .into());
            }
        }
    };
    let rule = SemanticFaceRule {
        occurrence_id,
        face_id,
        kind,
    };
    rule.validate()?;
    Ok(rule)
}
fn appearance_json<T: serde::de::DeserializeOwned>(
    args: &mut impl Iterator<Item = OsString>,
    flag: &str,
) -> Result<T, Error> {
    let source = args
        .next()
        .ok_or_else(|| format!("{flag} requires a native JSON path"))?;
    NativePath::from_os_str(&source)?;
    let mut bytes = Vec::new();
    File::open(PathBuf::from(source))?
        .take(64 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 64 * 1024 {
        return Err("appearance input JSON exceeds byte limit".into());
    }
    Ok(serde_json::from_slice(&bytes)?)
}
fn optical_json(args: &mut impl Iterator<Item = OsString>) -> Result<OpticalRequest, Error> {
    let source = args
        .next()
        .ok_or("--optical-study requires a native JSON path")?;
    NativePath::from_os_str(&source)?;
    let mut bytes = Vec::new();
    File::open(PathBuf::from(source))?
        .take(MAX_OPTICAL_REQUEST_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    Ok(OpticalRequest::decode(&bytes)?)
}
fn process_scope_kind(
    args: &mut impl Iterator<Item = OsString>,
    name: &str,
) -> Result<SurfaceScopeKind, Error> {
    match text(args, name)?.as_str() {
        "definition" => Ok(SurfaceScopeKind::Definition),
        "occurrence" => Ok(SurfaceScopeKind::Occurrence),
        _ => Err(format!("{name} must be definition or occurrence").into()),
    }
}
pub fn parse(
    mut args: impl Iterator<Item = OsString>,
    mut engine: Option<PathBuf>,
    mut store: Option<PathBuf>,
) -> Result<Option<Options>, Error> {
    let mode = text(&mut args, "project")?;
    if mode.starts_with("--list-") {
        let mut operations = Vec::new();
        for flag in std::iter::once(OsString::from(&mode)).chain(args) {
            match flag.to_str() {
                Some("--list-printers") => operations.push(Operation::ListPrinters),
                Some("--list-materials") => operations.push(Operation::ListMaterials),
                Some("--engine") | Some("--store") => {
                    return Err("give --engine/--store before project".into());
                }
                _ => return Err(format!("unrecognized listing argument {flag:?}").into()),
            }
        }
        return Ok(Some(Options {
            command: Command::Project {
                workflow: Workflow {
                    mode: "list".into(),
                    path: NativePath::from_os_str(std::ffi::OsStr::new("."))?,
                    read_only: true,
                    operations,
                    inspections: Vec::new(),
                },
                plane: None,
                output: None,
                manufacturing_output: None,
                replay_output: None,
                surface_image_output: None,
                appearance_report_output: None,
                optical_report_output: None,
            },
            engine: engine.unwrap_or(
                env::current_exe()?
                    .with_file_name(format!("spiling-engine{}", env::consts::EXE_SUFFIX)),
            ),
            store,
        }));
    }
    if !matches!(
        mode.as_str(),
        "create" | "edit" | "save" | "open" | "inspect" | "recover"
    ) {
        return Err("project requires create, edit, save, open, inspect or recover".into());
    }
    let target = path(&mut args, "project .spil file")?;
    let mut read_only = mode == "inspect";
    let mut operations = Vec::new();
    let mut import_options = ModelImportOptions::default();
    let mut confirm_ambiguous = false;
    let mut load_axis_local: Option<[f64; 3]> = None;
    let mut send_start_print = false;
    let mut send_filename: Option<String> = None;
    let mut send_timeout_seconds: u32 = 60;
    let mut bambu_access_code: Option<String> = None;
    let mut moonraker_api_key: Option<String> = None;
    let mut prusalink_storage = String::from("usb");
    let mut bambu_ftps_port: u16 = 990;
    let mut bambu_mqtt_port: u16 = 8883;
    let mut layout_style = LayoutStyle::Balanced;
    let mut plane = None;
    let mut output = None;
    let mut manufacturing_output = None;
    let mut replay_output = None;
    let mut surface_image_output = None;
    let mut appearance_report_output = None;
    let mut optical_report_output = None;
    let mut inspections = Vec::new();
    let mut quality = None;
    let mut priority = None;
    let mut supports = None;
    let mut support_interface = None;
    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--printer") => {
                operations.push(Operation::Printer(text(&mut args, "--printer SETUP")?))
            }
            Some("--material") => operations.push(Operation::Defaults(
                text(&mut args, "--material FAMILY_OR_FILAMENT")?,
                QualityPreset::Standard,
                None,
                None,
                PrintPriority::Balanced,
            )),
            Some("--quality") => set_once(
                &mut quality,
                defaults::quality(&text(&mut args, "--quality draft|standard|fine")?)?,
                "--quality",
            )?,
            Some("--priority") => set_once(
                &mut priority,
                defaults::priority(&text(
                    &mut args,
                    "--priority balanced|fast|surface|precision|strength",
                )?)?,
                "--priority",
            )?,
            Some("--infill") => {
                let pattern = text(
                    &mut args,
                    "--infill cross-hatch|lightning|rectilinear|grid|gyroid|cathedral",
                )?;
                let policy = match pattern.as_str() {
                    "cross-hatch" | "cross_hatch" => SparseInfillPolicy::CrossHatch,
                    "lightning" => SparseInfillPolicy::Lightning,
                    "rectilinear" => SparseInfillPolicy::Fine,
                    "grid" => SparseInfillPolicy::Grid,
                    "gyroid" => SparseInfillPolicy::Gyroid,
                    "cathedral" => SparseInfillPolicy::web_roof(),
                    _ => return Err(format!("unknown --infill {pattern:?}; choose cross-hatch, lightning, rectilinear, grid, gyroid or cathedral").into()),
                };
                operations.push(Operation::Infill(Some(policy), None));
            }
            Some("--infill-percent") => {
                let percent: f64 = text(&mut args, "--infill-percent 0..100")?.parse()?;
                if !percent.is_finite() || !(0.0..=100.0).contains(&percent) {
                    return Err("--infill-percent must be finite and between 0 and 100".into());
                }
                operations.push(Operation::Infill(None, Some(percent / 100.0)));
            }
            Some("--supports") => set_once(
                &mut supports,
                defaults::supports(&text(&mut args, "--supports on|off")?)?,
                "--supports",
            )?,
            Some("--support-interface-material") => set_once(
                &mut support_interface,
                text(&mut args, "--support-interface-material FAMILY_OR_FILAMENT")?,
                "--support-interface-material",
            )?,
            Some("--list-printers") => operations.push(Operation::ListPrinters),
            Some("--list-materials") => operations.push(Operation::ListMaterials),
            Some("--stock-match") => {
                let query = appearance_json::<spiling_contracts::stock::StockQuery>(
                    &mut args,
                    "--stock-match",
                )?;
                query.validate()?;
                operations.push(Operation::StockMatch(query));
            }
            Some("--stock-keep-recipe") => {
                let index = text(&mut args, "--stock-keep-recipe index")?.parse::<usize>()?;
                let name = text(&mut args, "--stock-keep-recipe name")?;
                operations.push(Operation::StockKeepPair(index, name));
            }
            Some("--stock-keep-filament") => operations.push(Operation::StockKeepSingle(
                text(&mut args, "--stock-keep-filament index")?.parse::<usize>()?,
            )),
            Some("--stock-study") => operations.push(Operation::StockStudy),
            Some("--optical-study") => {
                operations.push(Operation::OpticalStudy(optical_json(&mut args)?))
            }
            Some("--apply-optical") => {
                let index =
                    text(&mut args, "--apply-optical construction index")?.parse::<u16>()?;
                let bindings = appearance_json::<[OpticalMaterialBinding; 2]>(
                    &mut args,
                    "--apply-optical bindings",
                )?;
                operations.push(Operation::ApplyOptical(index, bindings));
            }
            Some("--optical-compare") => operations.push(Operation::OpticalCompare),
            Some("--optical-accept") => {
                let choice = match text(&mut args, "--optical-accept")?.as_str() {
                    "requested" => OpticalChoice::Requested,
                    "best" => OpticalChoice::Best,
                    index => OpticalChoice::Candidate(index.parse()?),
                };
                operations.push(Operation::OpticalAccept(Some(choice)));
            }
            Some("--optical-accept-report") => operations.push(Operation::OpticalAccept(None)),
            Some("--optical-report") => {
                let destination = args
                    .next()
                    .ok_or("--optical-report requires a native destination")?;
                NativePath::from_os_str(&destination)?;
                set_once(
                    &mut optical_report_output,
                    PathBuf::from(destination),
                    "--optical-report",
                )?;
                operations.push(Operation::OpticalReport);
            }
            Some("--appearance-palette") => operations.push(Operation::AppearancePalette(path(
                &mut args,
                "--appearance-palette",
            )?)),
            Some("--appearance-target") => {
                let target: AppearanceTarget = appearance_json(&mut args, "--appearance-target")?;
                target.validate()?;
                operations.push(Operation::AppearanceTarget(target));
            }
            Some("--appearance-limits") => {
                let limits: SearchLimits = appearance_json(&mut args, "--appearance-limits")?;
                limits.validate()?;
                operations.push(Operation::AppearanceLimits(limits));
            }
            Some("--appearance-compare") => operations.push(Operation::AppearanceCompare),
            Some("--appearance-accept") => {
                let key = text(&mut args, "--appearance-accept")?;
                operations.push(Operation::AppearanceAccept(Some(key)));
            }
            Some("--appearance-accept-report") => {
                operations.push(Operation::AppearanceAccept(None))
            }
            Some("--appearance-report") => {
                let destination = args
                    .next()
                    .ok_or("--appearance-report requires a native destination")?;
                NativePath::from_os_str(&destination)?;
                set_once(
                    &mut appearance_report_output,
                    PathBuf::from(destination),
                    "--appearance-report",
                )?;
                operations.push(Operation::AppearanceReport);
            }
            Some("--help" | "-h") => return Ok(None),
            Some("--engine") => set_once(
                &mut engine,
                PathBuf::from(args.next().ok_or("--engine requires a path")?),
                "--engine",
            )?,
            Some("--store") => set_once(
                &mut store,
                PathBuf::from(args.next().ok_or("--store requires a native path")?),
                "--store",
            )?,
            Some("--read-only") if !read_only => read_only = true,
            Some("--section") => set_once(
                &mut plane,
                geometry::parse_plane(&text(&mut args, "--section")?)?,
                "--section",
            )?,
            Some("--out") => set_once(
                &mut output,
                PathBuf::from(args.next().ok_or("--out requires a path")?),
                "--out",
            )?,
            Some("--inspect-face") => {
                let occurrence = OccurrenceId::new(text(&mut args, "--inspect-face")?.parse()?)?;
                let face = FaceId::parse(text(&mut args, "--inspect-face face")?)?;
                if inspections.len() >= MAX_NATIVE_FACES as usize {
                    return Err("face inspection limit exceeded".into());
                }
                inspections.push((occurrence, face));
            }
            Some("--surface-finish") => {
                let occurrence =
                    OccurrenceId::new(text(&mut args, "--surface-finish occurrence")?.parse()?)?;
                let face = FaceId::parse(text(&mut args, "--surface-finish face")?)?;
                let scope = match text(&mut args, "--surface-finish scope")?.as_str() {
                    "definition" => SurfaceScopeKind::Definition,
                    "occurrence" => SurfaceScopeKind::Occurrence,
                    _ => {
                        return Err(
                            "--surface-finish scope must be definition or occurrence".into()
                        );
                    }
                };
                let json = text(&mut args, "--surface-finish finish JSON")?;
                if json.len() > MAX_SURFACE_DOCUMENT_BYTES {
                    return Err("surface finish JSON exceeds the document byte limit".into());
                }
                let finish: SurfaceFinish = serde_json::from_str(&json)?;
                finish.validate()?;
                operations.push(Operation::SurfaceFinish(occurrence, face, scope, finish));
            }
            Some("--surface-image") => {
                let occurrence =
                    OccurrenceId::new(text(&mut args, "--surface-image occurrence")?.parse()?)?;
                let face = FaceId::parse(text(&mut args, "--surface-image face")?)?;
                let scope = match text(&mut args, "--surface-image scope")?.as_str() {
                    "definition" => SurfaceScopeKind::Definition,
                    "occurrence" => SurfaceScopeKind::Occurrence,
                    _ => {
                        return Err("--surface-image scope must be definition or occurrence".into());
                    }
                };
                let source = path(&mut args, "--surface-image source")?;
                let json = text(&mut args, "--surface-image parameters JSON")?;
                if json.len() > MAX_SURFACE_DOCUMENT_BYTES {
                    return Err("surface image parameters exceed the document byte limit".into());
                }
                let parameters: ImageReliefParameters = serde_json::from_str(&json)?;
                parameters.validate()?;
                operations.push(Operation::SurfaceImage(
                    occurrence, face, scope, source, parameters,
                ));
            }
            Some("--surface-image-out") => {
                let hash = SourceHash::parse(text(&mut args, "--surface-image-out hash")?)?;
                let destination = args
                    .next()
                    .ok_or("--surface-image-out requires a native destination")?;
                NativePath::from_os_str(&destination)?;
                set_once(
                    &mut surface_image_output,
                    PathBuf::from(destination),
                    "--surface-image-out",
                )?;
                operations.push(Operation::ExportSurfaceImage(hash));
            }
            Some("--remove-surface-finish") => {
                operations.push(Operation::RemoveSurfaceFinish(SurfaceLayerId::new(
                    text(&mut args, "--remove-surface-finish")?.parse()?,
                )?));
            }
            Some("--surface-finish-enabled") => {
                let layer = SurfaceLayerId::new(
                    text(&mut args, "--surface-finish-enabled layer")?.parse()?,
                )?;
                let enabled = match text(&mut args, "--surface-finish-enabled boolean")?.as_str() {
                    "true" => true,
                    "false" => false,
                    _ => return Err("--surface-finish-enabled requires true or false".into()),
                };
                operations.push(Operation::SurfaceFinishEnabled(layer, enabled));
            }
            Some("--process-set") => {
                let occurrence =
                    OccurrenceId::new(text(&mut args, "--process-set occurrence")?.parse()?)?;
                let scope = process_scope_kind(&mut args, "--process-set scope")?;
                let value = ProcessValue::SparseFraction {
                    fraction: text(&mut args, "--process-set fraction")?.parse()?,
                };
                value.validate()?;
                operations.push(Operation::ProcessSet(occurrence, scope, value));
            }
            Some(flag) if flag.starts_with("--analysis-") => {
                operations.push(Operation::Analysis(analysis::parse(flag, &mut args)?));
            }
            Some("--process-set-box") => {
                let occurrence =
                    OccurrenceId::new(text(&mut args, "--process-set-box occurrence")?.parse()?)?;
                let scope = process_scope_kind(&mut args, "--process-set-box scope")?;
                let min = [
                    text(&mut args, "--process-set-box min X mm")?.parse()?,
                    text(&mut args, "--process-set-box min Y mm")?.parse()?,
                    text(&mut args, "--process-set-box min Z mm")?.parse()?,
                ];
                let max = [
                    text(&mut args, "--process-set-box max X mm")?.parse()?,
                    text(&mut args, "--process-set-box max Y mm")?.parse()?,
                    text(&mut args, "--process-set-box max Z mm")?.parse()?,
                ];
                ProcessSelector::SourceBoxMm { min, max }.validate()?;
                let fraction = text(&mut args, "--process-set-box fraction")?.parse()?;
                ProcessValue::SparseFraction { fraction }.validate()?;
                let permission = text(&mut args, "--process-set-box separator permission")?;
                let interface = match permission.as_str() {
                    "none" => None,
                    "separator-wall" => Some(ProcessInterfacePermission::SeparatorWall),
                    permission => {
                        let thickness = permission
                            .strip_prefix("horizontal-diaphragm:")
                            .ok_or(
                                "--process-set-box requires explicit none, separator-wall or horizontal-diaphragm:MM permission",
                            )?;
                        let interface = ProcessInterfacePermission::HorizontalDiaphragm {
                            thickness_mm: thickness.parse()?,
                        };
                        interface.validate()?;
                        Some(interface)
                    }
                };
                operations.push(Operation::ProcessSetBox {
                    occurrence,
                    scope,
                    min,
                    max,
                    fraction,
                    interface,
                });
            }
            Some("--process-reset") => {
                let occurrence =
                    OccurrenceId::new(text(&mut args, "--process-reset occurrence")?.parse()?)?;
                let scope = process_scope_kind(&mut args, "--process-reset scope")?;
                operations.push(Operation::ProcessReset(occurrence, scope));
            }
            Some("--check-interior-default") => operations.push(Operation::CheckInteriorDefault),
            Some("--interior-policy-edit") => {
                let json = text(&mut args, "--interior-policy-edit JSON")?;
                if json.len() > 4096 {
                    return Err("interior policy edit exceeds control bound".into());
                }
                operations.push(Operation::InteriorPolicy(serde_json::from_str(&json)?));
            }
            Some("--process-edit") => {
                let json = text(&mut args, "--process-edit JSON")?;
                if json.len() > MAX_PROCESS_DOCUMENT_BYTES {
                    return Err("process edit JSON exceeds the document byte limit".into());
                }
                operations.push(Operation::ProcessEdit(serde_json::from_str(&json)?));
            }
            Some("--process-resolve") => operations.push(Operation::ProcessResolve(
                OccurrenceId::new(text(&mut args, "--process-resolve occurrence")?.parse()?)?,
            )),
            Some("--hardware") => {
                use std::io::Read;
                let file = PathBuf::from(
                    args.next()
                        .ok_or("--hardware requires portable capture JSON")?,
                );
                let mut bytes = Vec::new();
                std::fs::File::open(file)?
                    .take(24577)
                    .read_to_end(&mut bytes)?;
                if bytes.len() > 24576 {
                    return Err("hardware capture exceeds 24 KiB".into());
                }
                let capture: spiling_contracts::hardware::ProjectHardwareCapture =
                    serde_json::from_slice(&bytes)?;
                capture.validate()?;
                operations.push(Operation::Hardware(Some(Arc::new(capture))));
            }
            Some("--hardware-clear") => operations.push(Operation::Hardware(None)),
            Some("--hardware-local") => {
                let machine = text(&mut args, "--hardware-local MACHINE_UUID PLATE_UUID FACE")?;
                let plate = text(&mut args, "--hardware-local MACHINE_UUID PLATE_UUID FACE")?;
                let face = text(&mut args, "--hardware-local MACHINE_UUID PLATE_UUID FACE")?;
                spiling_contracts::library::validate_library_uuid(&machine)?;
                spiling_contracts::library::validate_library_uuid(&plate)?;
                operations.push(Operation::LocalHardware(machine, plate, face));
            }
            Some("--intent") => operations.push(Operation::Intent(intent(&mut args)?.into())),
            Some("--evaluate") => {
                operations.push(Operation::EvaluateAlternative(intent(&mut args)?.into()))
            }
            Some("--compare-option") => operations.push(Operation::EvaluateOption(
                SourceHash::parse(text(&mut args, "--compare-option ID")?)?,
            )),
            Some("--options") => operations.push(Operation::ListOptions),
            Some("--get-option") => operations.push(Operation::GetOption(SourceHash::parse(
                text(&mut args, "--get-option ID")?,
            )?)),
            Some("--keep-option") => {
                let name = text(&mut args, "--keep-option NAME")?;
                if name.is_empty()
                    || name.len() > MAX_MANUFACTURING_OPTION_NAME_BYTES
                    || name.trim() != name
                    || name.chars().any(char::is_control)
                {
                    return Err("--keep-option name must be 1..128 bytes without surrounding whitespace or controls".into());
                }
                operations.push(Operation::KeepOption(name));
            }
            Some("--remove-option") => operations.push(Operation::RemoveOption(SourceHash::parse(
                text(&mut args, "--remove-option ID")?,
            )?)),
            Some("--apply-option") => operations.push(Operation::ApplyOption(SourceHash::parse(
                text(&mut args, "--apply-option ID")?,
            )?)),
            Some("--library") => {
                let path = args.next().ok_or("--library requires an absolute path")?;
                if !std::path::Path::new(&path).is_absolute() {
                    return Err("--library must be absolute".into());
                }
                operations.push(Operation::LibraryLocation(NativePath::from_os_str(&path)?));
            }
            Some("--library-use") => {
                let id = text(&mut args, "--library-use FILAMENT_UUID")?;
                spiling_contracts::library::validate_library_uuid(&id)?;
                operations.push(Operation::UseLibraryFilament(id));
            }
            Some("--project-recipes") => operations.push(Operation::ProjectRecipes),
            Some("--recipe-import") => {
                let transfer: spiling_contracts::library::RecipeTransfer =
                    appearance_json(&mut args, "--recipe-import")?;
                transfer.validate()?;
                operations.push(Operation::RecipeImport(transfer));
            }
            Some("--recipe-use" | "--recipe-save" | "--recipe-inspect" | "--recipe-study") => {
                let id = text(&mut args, "recipe UUID")?;
                spiling_contracts::library::validate_library_uuid(&id)?;
                operations.push(match arg.to_str().expect("matched UTF-8 recipe flag") {
                    "--recipe-use" => Operation::RecipeUse(id),
                    "--recipe-save" => Operation::RecipeSave(id),
                    "--recipe-inspect" => Operation::RecipeInspect(id),
                    _ => {
                        let context: spiling_contracts::library::RecipeStudyContext =
                            appearance_json(&mut args, "--recipe-study")?;
                        context.validate()?;
                        Operation::RecipeStudy(id, context)
                    }
                });
            }
            Some("--recipe-capture") => {
                let name = text(&mut args, "--recipe-capture NAME")?;
                let ingredients = appearance_json(&mut args, "--recipe-capture INGREDIENTS_JSON")?;
                operations.push(Operation::RecipeCapture(name, ingredients));
            }
            Some("--project-materials") => operations.push(Operation::ProjectMaterials),
            Some("--project-material-profile") => {
                let id = text(&mut args, "--project-material-profile FILAMENT_UUID")?;
                spiling_contracts::library::validate_library_uuid(&id)?;
                let profile = text(&mut args, "--project-material-profile PROFILE_ID")?;
                let revision = text(&mut args, "--project-material-profile PROFILE_REVISION")?;
                let setup: MaterialToolSetup = serde_json::from_str(&text(
                    &mut args,
                    "--project-material-profile SETUP_JSON",
                )?)?;
                setup.validate()?;
                operations.push(Operation::ProjectMaterialProfile(
                    id, profile, revision, setup,
                ));
            }
            Some("--material-catalog") => {
                let file = args
                    .next()
                    .ok_or("--material-catalog requires a native JSON path")?;
                NativePath::from_os_str(&file)?;
                let mut bytes = Vec::new();
                File::open(PathBuf::from(file))?
                    .take(MAX_PROFILE_JSON_BYTES as u64 + 1)
                    .read_to_end(&mut bytes)?;
                if bytes.len() > MAX_PROFILE_JSON_BYTES as usize {
                    return Err("material catalog exceeds profile JSON byte limit".into());
                }
                let catalog: MaterialCatalog = serde_json::from_slice(&bytes)?;
                catalog.validate()?;
                operations.push(Operation::MaterialReview(Box::new(MaterialReviewRequest {
                    catalog: Some(catalog),
                    query: String::new(),
                    offset: 0,
                })));
            }
            Some("--material-inspect") => {
                operations.push(Operation::MaterialReview(Box::new(MaterialReviewRequest {
                    catalog: None,
                    query: String::new(),
                    offset: 0,
                })))
            }
            Some("--material-search") => {
                let query = text(&mut args, "--material-search")?;
                MaterialReviewRequest {
                    catalog: None,
                    query: query.clone(),
                    offset: 0,
                }
                .validate()?;
                operations.push(Operation::MaterialSearch(query));
            }
            Some("--material-page") => {
                let offset = text(&mut args, "--material-page")?.parse()?;
                MaterialReviewRequest {
                    catalog: None,
                    query: String::new(),
                    offset,
                }
                .validate()?;
                operations.push(Operation::MaterialPage(offset));
            }
            Some("--material-select") => operations.push(Operation::MaterialSelect(
                text(&mut args, "--material-select profile ID")?,
                text(&mut args, "--material-select profile revision")?,
            )),
            Some(flag @ ("--material-profile" | "--tool-profile")) => {
                let tool_id = if flag == "--tool-profile" {
                    Some(text(&mut args, "--tool-profile tool ID")?)
                } else {
                    None
                };
                let file = args
                    .next()
                    .ok_or("--material-profile requires a native JSON path")?;
                NativePath::from_os_str(&file)?;
                let mut bytes = Vec::new();
                File::open(PathBuf::from(file))?
                    .take(MAX_PROFILE_JSON_BYTES as u64 + 1)
                    .read_to_end(&mut bytes)?;
                if bytes.len() > MAX_PROFILE_JSON_BYTES as usize {
                    return Err("material profile exceeds profile JSON byte limit".into());
                }
                let selection: MaterialProfileSelection = serde_json::from_slice(&bytes)?;
                selection.validate()?;
                operations.push(Operation::MaterialProfile(tool_id, Box::new(selection)));
            }
            Some("--preflight") => operations.push(Operation::Preflight),
            Some("--layout") => {
                let path =
                    PathBuf::from(args.next().ok_or("--layout requires a request JSON path")?);
                let mut bytes = Vec::new();
                File::open(path)?.take(16385).read_to_end(&mut bytes)?;
                if bytes.len() > 16384 {
                    return Err("layout request exceeds 16 KiB".into());
                }
                let request: LayoutRequest = serde_json::from_slice(&bytes)?;
                request.validate()?;
                operations.push(Operation::PrepareLayout(request));
            }
            Some("--plate" | "--plate-create" | "--plate-rename" | "--plate-duplicate") => {
                let value = text(&mut args, "plate")?;
                operations.push(Operation::Plate(match arg.to_str().unwrap() {
                    "--plate" => plates::Action::Select(value),
                    "--plate-create" => plates::Action::Create(value),
                    "--plate-rename" => plates::Action::Rename(value),
                    _ => plates::Action::Duplicate(value),
                }));
            }
            Some("--plate-remove") => operations.push(Operation::Plate(plates::Action::Remove)),
            Some("--plate-move" | "--plate-copy") => {
                let target = text(&mut args, "destination plate")?;
                let occurrence = OccurrenceId::new(text(&mut args, "occurrence")?.parse()?)?;
                operations.push(Operation::Plate(plates::Action::Transfer {
                    target,
                    occurrence,
                    copy: arg == "--plate-copy",
                }));
            }
            Some("--plate-edit") => {
                let file = args.next().ok_or("--plate-edit requires a JSON path")?;
                NativePath::from_os_str(&file)?;
                let mut bytes = Vec::new();
                File::open(PathBuf::from(file))?
                    .take(16385)
                    .read_to_end(&mut bytes)?;
                if bytes.len() > 16 * 1024 {
                    return Err("plate edit exceeds 16 KiB".into());
                }
                let edit: spiling_contracts::project::PrintLayoutEdit =
                    serde_json::from_slice(&bytes)?;
                edit.validate()?;
                operations.push(Operation::Plate(plates::Action::Edit(edit)));
            }
            Some(
                "--arrange" | "--make-copies" | "--make-copies-across-plates" | "--fill-plate",
            ) => {
                let template = if arg == "--arrange" {
                    None
                } else {
                    Some(OccurrenceId::new(
                        text(&mut args, "layout occurrence")?.parse()?,
                    )?)
                };
                let quantity = if arg == "--make-copies" || arg == "--make-copies-across-plates" {
                    text(&mut args, "quantity")?.parse()?
                } else if arg == "--fill-plate" {
                    text(&mut args, "quantity ceiling")?.parse()?
                } else {
                    1
                };
                let objective = if arg == "--arrange" {
                    LayoutObjective::Arrange
                } else if arg == "--make-copies" || arg == "--make-copies-across-plates" {
                    LayoutObjective::Copies
                } else {
                    LayoutObjective::Fill
                };
                // The same defaults as the workbench; --layout-style overrides.
                let mut request = LayoutRequest::new(objective, template, quantity);
                request.use_additional_plates = arg == "--make-copies-across-plates";
                request.style = layout_style;
                request.validate()?;
                operations.push(Operation::PrepareLayout(request));
            }
            Some("--layout-style") => {
                layout_style = match text(&mut args, "--layout-style")?.as_str() {
                    "balanced" => LayoutStyle::Balanced,
                    "dense" => LayoutStyle::Dense,
                    other => {
                        return Err(format!(
                            "--layout-style must be balanced or dense, not {other}"
                        )
                        .into());
                    }
                };
            }
            Some("--apply-layout") => operations.push(Operation::ApplyLayout),
            Some("--place-all-on-bed" | "--center-all-on-bed" | "--auto-orient-all") => {
                operations.push(Operation::PlaceOnBed(
                    None,
                    arg == "--center-all-on-bed",
                    arg == "--auto-orient-all",
                ));
            }
            Some("--place-on-bed" | "--center-on-bed" | "--auto-orient") => {
                let center = arg == "--center-on-bed";
                let auto_orient = arg == "--auto-orient";
                let id = OccurrenceId::new(
                    text(&mut args, "--place-on-bed/--center-on-bed/--auto-orient")?.parse()?,
                )?;
                operations.push(Operation::PlaceOnBed(Some(id), center, auto_orient));
            }
            Some("--lay-flat-face") => {
                let spec = text(&mut args, "--lay-flat-face <occurrence_id>:<face_id>")?;
                let (occ_raw, face_raw) = spec
                    .split_once(':')
                    .ok_or("--lay-flat-face expects <occurrence_id>:<face_id>")?;
                let id = OccurrenceId::new(occ_raw.parse()?)?;
                let face = FaceId::parse(face_raw)?;
                operations.push(Operation::LayFlatFace(id, face));
            }
            Some("--load-axis") => {
                let raw = text(&mut args, "--load-axis x,y,z")?;
                let comps: Vec<f64> = raw
                    .split(',')
                    .map(|c| c.trim().parse::<f64>())
                    .collect::<Result<Vec<_>, _>>()?;
                if comps.len() != 3 || !comps.iter().all(|c| c.is_finite()) {
                    return Err(
                        "--load-axis expects three finite comma-separated numbers x,y,z".into(),
                    );
                }
                load_axis_local = Some([comps[0], comps[1], comps[2]]);
            }
            Some("--propose-orientations") => {
                let id = OccurrenceId::new(text(&mut args, "--propose-orientations")?.parse()?)?;
                operations.push(Operation::ProposeOrientations(id, None));
            }
            Some("--orient-goal") => {
                let spec = text(
                    &mut args,
                    "--orient-goal <occurrence_id>:<least-support|fastest|cosmetic|strongest>",
                )?;
                let (occ_raw, goal_raw) = spec.split_once(':').ok_or(
                    "--orient-goal expects <occurrence_id>:<least-support|fastest|cosmetic|strongest>",
                )?;
                let id = OccurrenceId::new(occ_raw.parse()?)?;
                let goal = match goal_raw {
                    "least-support" => OrientationGoal::LeastSupport,
                    "fastest" => OrientationGoal::Fastest,
                    "cosmetic" => OrientationGoal::BestCosmeticSurface,
                    "strongest" => OrientationGoal::StrongestLoadAxis,
                    other => {
                        return Err(format!(
                            "--orient-goal must be least-support, fastest, cosmetic, or strongest, not {other:?}"
                        )
                        .into());
                    }
                };
                operations.push(Operation::OrientGoal(id, goal, None));
            }
            Some("--compile") => operations.push(Operation::Compile),
            Some("--verify") => operations.push(Operation::Verify),
            Some("--start-print") => send_start_print = true,
            Some("--send-filename") => {
                send_filename = Some(text(&mut args, "--send-filename")?);
            }
            Some("--send-timeout") => {
                let s: u32 = text(&mut args, "--send-timeout <5..=600>")?.parse()?;
                if !(5..=600).contains(&s) {
                    return Err("--send-timeout must be in 5..=600 seconds".into());
                }
                send_timeout_seconds = s;
            }
            Some("--access-code") => {
                let raw = text(&mut args, "--access-code")?;
                let resolved = if let Some(var) = raw.strip_prefix("env:") {
                    env::var(var).map_err(|_| format!("environment variable {var:?} is not set"))?
                } else {
                    raw
                };
                bambu_access_code = Some(resolved);
            }
            Some("--api-key") => {
                let raw = text(&mut args, "--api-key")?;
                let resolved = if let Some(var) = raw.strip_prefix("env:") {
                    env::var(var).map_err(|_| format!("environment variable {var:?} is not set"))?
                } else {
                    raw
                };
                moonraker_api_key = Some(resolved);
            }
            Some("--ftps-port") => {
                bambu_ftps_port = text(&mut args, "--ftps-port")?.parse()?;
            }
            Some("--mqtt-port") => {
                bambu_mqtt_port = text(&mut args, "--mqtt-port")?.parse()?;
            }
            Some("--send-moonraker") => {
                let raw = text(&mut args, "--send-moonraker <[http(s)://]host[:port]>")?;
                let (host, port, use_tls) = parse_cli_lan_host_port(&raw, 7125)?;
                let target = MoonrakerTarget {
                    host,
                    port,
                    start_print: send_start_print,
                    use_tls,
                };
                target.validate()?;
                let filename = send_filename
                    .clone()
                    .unwrap_or_else(|| "spiling-plate.gcode".to_owned());
                operations.push(Operation::SendToPrinter {
                    target: spiling_contracts::native::PrinterDeliveryTarget::Moonraker {
                        target,
                        api_key: None,
                    },
                    filename,
                    timeout_seconds: send_timeout_seconds,
                });
            }
            Some("--prusalink-storage") => {
                let s = text(&mut args, "--prusalink-storage usb|local")?;
                if !matches!(s.as_str(), "usb" | "local") {
                    return Err("--prusalink-storage must be \"usb\" or \"local\"".into());
                }
                prusalink_storage = s;
            }
            Some("--send-prusalink") => {
                let raw = text(&mut args, "--send-prusalink <[http(s)://]host[:port]>")?;
                let (host, port, use_tls) = parse_cli_lan_host_port(&raw, 80)?;
                let target = PrusaLinkTarget {
                    host,
                    port,
                    storage: prusalink_storage.clone(),
                    start_print: send_start_print,
                    use_tls,
                };
                target.validate()?;
                let filename = send_filename
                    .clone()
                    .unwrap_or_else(|| "spiling-plate.gcode".to_owned());
                operations.push(Operation::SendToPrinter {
                    target: spiling_contracts::native::PrinterDeliveryTarget::PrusaLink {
                        target,
                        api_key: String::new(),
                    },
                    filename,
                    timeout_seconds: send_timeout_seconds,
                });
            }
            Some("--send-octoprint") => {
                let raw = text(&mut args, "--send-octoprint <[http(s)://]host[:port]>")?;
                let (host, port, use_tls) = parse_cli_lan_host_port(&raw, 80)?;
                let target = OctoPrintTarget {
                    host,
                    port,
                    start_print: send_start_print,
                    use_tls,
                };
                target.validate()?;
                let filename = send_filename
                    .clone()
                    .unwrap_or_else(|| "spiling-plate.gcode".to_owned());
                operations.push(Operation::SendToPrinter {
                    target: spiling_contracts::native::PrinterDeliveryTarget::OctoPrint {
                        target,
                        api_key: String::new(),
                    },
                    filename,
                    timeout_seconds: send_timeout_seconds,
                });
            }
            Some("--ams-slot") => {
                let spec = text(&mut args, "--ams-slot <occ:slot>")?;
                let (occ_s, slot_s) = spec
                    .split_once(':')
                    .ok_or("--ams-slot expects <occurrence_id:slot>")?;
                let occ = OccurrenceId::new(occ_s.parse::<u32>()?)?;
                let slot = slot_s.parse::<u8>()?;
                if usize::from(slot) >= MAX_AMS_SLOTS {
                    return Err(format!("--ams-slot index must be in 0..{MAX_AMS_SLOTS}").into());
                }
                operations.push(Operation::AmsOccurrenceSlot(occ, slot));
            }
            Some("--support-build-plate-only") => {
                operations.push(Operation::SupportTuning {
                    build_plate_only: Some(true),
                    overhang_threshold_deg: None,
                });
            }
            Some("--support-overhang-angle") => {
                let deg: f64 = text(&mut args, "--support-overhang-angle <15..=80>")?.parse()?;
                if !deg.is_finite() || !(15.0..=80.0).contains(&deg) {
                    return Err(
                        "--support-overhang-angle must be a finite angle in 15..=80 degrees".into(),
                    );
                }
                operations.push(Operation::SupportTuning {
                    build_plate_only: None,
                    overhang_threshold_deg: Some(deg),
                });
            }
            Some("--wall-order") => {
                let order = match text(
                    &mut args,
                    "--wall-order inner-first|outer-first|inner-outer-inner",
                )?
                .as_str()
                {
                    "inner-first" => WallOrderPolicy::InnerFirst,
                    "outer-first" => WallOrderPolicy::OuterFirst,
                    "inner-outer-inner" => WallOrderPolicy::InnerOuterInner,
                    other => {
                        return Err(format!(
                            "--wall-order must be inner-first, outer-first, or inner-outer-inner, not {other:?}"
                        )
                        .into());
                    }
                };
                operations.push(Operation::RecipePhysics(RecipePhysicsPatch {
                    wall_order: Some(order),
                    ..Default::default()
                }));
            }
            Some("--scarf-seam") => {
                let scarf = match text(&mut args, "--scarf-seam off|smooth")?.as_str() {
                    "off" => ScarfSeamPolicy::Disabled,
                    "smooth" => ScarfSeamPolicy::default(),
                    other => {
                        return Err(
                            format!("--scarf-seam must be off or smooth, not {other:?}").into()
                        );
                    }
                };
                operations.push(Operation::RecipePhysics(RecipePhysicsPatch {
                    scarf_seam: Some(scarf),
                    ..Default::default()
                }));
            }
            Some("--ironing") => {
                let on = parse_on_off(&text(&mut args, "--ironing on|off")?, "--ironing")?;
                operations.push(Operation::RecipePhysics(RecipePhysicsPatch {
                    ironing: Some(on.then(IroningPolicy::default)),
                    ..Default::default()
                }));
            }
            Some("--monotonic-top") => {
                let on = parse_on_off(
                    &text(&mut args, "--monotonic-top on|off")?,
                    "--monotonic-top",
                )?;
                operations.push(Operation::RecipePhysics(RecipePhysicsPatch {
                    monotonic_top: Some(on),
                    ..Default::default()
                }));
            }
            Some("--one-wall-top") => {
                let on =
                    parse_on_off(&text(&mut args, "--one-wall-top on|off")?, "--one-wall-top")?;
                operations.push(Operation::RecipePhysics(RecipePhysicsPatch {
                    one_wall_top: Some(on),
                    ..Default::default()
                }));
            }
            Some("--uniform-sheen") => {
                let on = parse_on_off(
                    &text(&mut args, "--uniform-sheen on|off")?,
                    "--uniform-sheen",
                )?;
                operations.push(Operation::RecipePhysics(RecipePhysicsPatch {
                    uniform_outer_sheen: Some(on),
                    ..Default::default()
                }));
            }
            Some("--elephant-foot") => {
                let mm: f64 = text(&mut args, "--elephant-foot <mm>")?.parse()?;
                if !mm.is_finite() || !(0.0..=1.0).contains(&mm) {
                    return Err("--elephant-foot must be finite in 0.0..=1.0 mm".into());
                }
                operations.push(Operation::RecipePhysics(RecipePhysicsPatch {
                    elephant_foot_mm: Some(mm),
                    ..Default::default()
                }));
            }
            Some("--hole-comp") => {
                let mm: f64 = text(&mut args, "--hole-comp <mm>")?.parse()?;
                if !mm.is_finite() || !(-0.5..=0.5).contains(&mm) {
                    return Err("--hole-comp must be finite in -0.5..=0.5 mm".into());
                }
                operations.push(Operation::RecipePhysics(RecipePhysicsPatch {
                    hole_compensation_mm: Some(mm),
                    ..Default::default()
                }));
            }
            Some("--xy-scale") => {
                let f: f64 = text(&mut args, "--xy-scale <0.95..=1.05>")?.parse()?;
                if !f.is_finite() || !(0.95..=1.05).contains(&f) {
                    return Err("--xy-scale must be finite in 0.95..=1.05".into());
                }
                operations.push(Operation::RecipePhysics(RecipePhysicsPatch {
                    xy_scale_factor: Some(f),
                    ..Default::default()
                }));
            }
            Some("--z-scale") => {
                let f: f64 = text(&mut args, "--z-scale <0.95..=1.05>")?.parse()?;
                if !f.is_finite() || !(0.95..=1.05).contains(&f) {
                    return Err("--z-scale must be finite in 0.95..=1.05".into());
                }
                operations.push(Operation::RecipePhysics(RecipePhysicsPatch {
                    z_scale_factor: Some(f),
                    ..Default::default()
                }));
            }
            Some("--avoid-crossing-walls") => {
                let on = parse_on_off(
                    &text(&mut args, "--avoid-crossing-walls on|off")?,
                    "--avoid-crossing-walls",
                )?;
                operations.push(Operation::RecipePhysics(RecipePhysicsPatch {
                    avoid_crossing_walls: Some(on),
                    ..Default::default()
                }));
            }
            Some("--brim") => {
                let brim = match text(&mut args, "--brim off|auto|narrow|always")?.as_str() {
                    "off" => None,
                    "auto" | "corners" => Some(BrimPolicy {
                        width_mm: 5.0,
                        separation_mm: 0.1,
                        placement: BrimPlacement::AutoCorners,
                    }),
                    "narrow" => Some(BrimPolicy {
                        width_mm: 5.0,
                        separation_mm: 0.1,
                        placement: BrimPlacement::NarrowTall,
                    }),
                    "always" | "all" => Some(BrimPolicy {
                        width_mm: 5.0,
                        separation_mm: 0.1,
                        placement: BrimPlacement::Always,
                    }),
                    other => {
                        return Err(format!(
                            "--brim must be off, auto, narrow, or always, not {other:?}"
                        )
                        .into());
                    }
                };
                operations.push(Operation::RecipePhysics(RecipePhysicsPatch {
                    brim: Some(brim),
                    ..Default::default()
                }));
            }
            Some("--skirt") => {
                let on = parse_on_off(&text(&mut args, "--skirt on|off")?, "--skirt")?;
                operations.push(Operation::RecipePhysics(RecipePhysicsPatch {
                    skirt: Some(on.then_some(SkirtPolicy {
                        loops: 2,
                        distance_mm: 3.0,
                        minimum_length_mm: 20.0,
                    })),
                    ..Default::default()
                }));
            }
            Some("--send-bambu-lan") => {
                let spec = text(&mut args, "--send-bambu-lan <host:serial>")?;
                let (raw_host, serial) = spec
                    .rsplit_once(':')
                    .ok_or("--send-bambu-lan expects <host:serial>")?;
                let host = raw_host
                    .strip_prefix('[')
                    .and_then(|s| s.strip_suffix(']'))
                    .unwrap_or(raw_host);
                let target = BambuLanTarget {
                    host: host.to_owned(),
                    serial: serial.to_owned(),
                    ftps_port: bambu_ftps_port,
                    mqtt_port: bambu_mqtt_port,
                    start_print: send_start_print,
                    bed_leveling: true,
                    flow_cali: false,
                    vibration_cali: false,
                    timelapse: false,
                    tls_cert_sha256: None,
                };
                target.validate()?;
                let filename = send_filename
                    .clone()
                    .unwrap_or_else(|| "spiling-plate.gcode.3mf".to_owned());
                operations.push(Operation::SendToPrinter {
                    target: spiling_contracts::native::PrinterDeliveryTarget::BambuLan {
                        target,
                        access_code: String::new(),
                    },
                    filename,
                    timeout_seconds: send_timeout_seconds,
                });
            }
            Some("--manufacturing-out") => {
                let value = args
                    .next()
                    .ok_or("--manufacturing-out requires a native path")?;
                NativePath::from_os_str(&value)?;
                set_once(
                    &mut manufacturing_output,
                    PathBuf::from(value),
                    "--manufacturing-out",
                )?;
                operations.push(Operation::ExportManufacturing);
            }
            Some("--replay-out") => {
                if !matches!(mode.as_str(), "create" | "inspect") {
                    return Err("--replay-out is valid only with project create or inspect".into());
                }
                let value = args
                    .next()
                    .ok_or("--replay-out requires a native file path")?;
                NativePath::from_os_str(&value)?;
                set_once(&mut replay_output, PathBuf::from(value), "--replay-out")?;
                operations.push(Operation::ExportReplay);
            }
            Some("--import-units") => {
                import_options.stl_unit = Some(match text(&mut args, "--import-units")?.as_str() {
                    "mm" => SourceUnit::Millimetre,
                    "cm" => SourceUnit::Centimetre,
                    "um" | "µm" => SourceUnit::Micrometre,
                    "m" => SourceUnit::Metre,
                    "inch" | "in" => SourceUnit::Inch,
                    "ft" | "foot" => SourceUnit::Foot,
                    _ => return Err("--import-units expects mm, cm, um, m, inch or ft".into()),
                })
            }
            Some("--source-plate") => {
                import_options.source_plate = Some(text(&mut args, "--source-plate")?.parse()?)
            }
            Some("--repair-mesh") => {
                import_options.repair_mesh = true;
            }
            Some("--import") => operations.push(Operation::Import(
                path(&mut args, "--import")?,
                std::mem::take(&mut import_options),
            )),
            Some("--confirm-ambiguous") => {
                confirm_ambiguous = true;
            }
            Some("--reload" | "--reload-preview") => {
                let preview_only = arg == "--reload-preview";
                let flag = if preview_only {
                    "--reload-preview"
                } else {
                    "--reload"
                };
                let spec = text(&mut args, flag)?;
                let (definition_id, source) = if let Some((id, p)) = spec.split_once('=') {
                    (
                        Some(DefinitionId::parse(id)?),
                        NativePath::from_os_str(std::ffi::OsStr::new(p))?,
                    )
                } else {
                    (None, NativePath::from_os_str(std::ffi::OsStr::new(&spec))?)
                };
                operations.push(Operation::ReloadDefinition {
                    definition_id,
                    source,
                    options: std::mem::take(&mut import_options),
                    preview_only,
                    confirm_ambiguous: false,
                });
            }
            Some("--face-rule") => {
                let spec = text(&mut args, "--face-rule")?;
                operations.push(Operation::AddFaceRule(parse_face_rule(&spec)?));
            }
            Some("--clear-face-rules") => {
                let occ =
                    if args.peek().and_then(|next| next.to_str()).is_some_and(|s| {
                        !s.starts_with('-') && s.chars().all(|c| c.is_ascii_digit())
                    }) {
                        let raw = text(&mut args, "--clear-face-rules [OCC]")?;
                        Some(OccurrenceId::new(raw.parse()?)?)
                    } else {
                        None
                    };
                operations.push(Operation::ClearFaceRules(occ));
            }
            Some("--pause-at-layer") => {
                let spec = text(&mut args, "--pause-at-layer LAYER[:MESSAGE]")?;
                operations.push(Operation::AddLayerPause(parse_layer_pause(
                    &spec,
                    LayerPauseKind::Pause,
                )?));
            }
            Some("--filament-change-at-layer") => {
                let spec = text(&mut args, "--filament-change-at-layer LAYER[:MESSAGE]")?;
                operations.push(Operation::AddLayerPause(parse_layer_pause(
                    &spec,
                    LayerPauseKind::FilamentChange,
                )?));
            }
            Some("--clear-layer-pauses") => operations.push(Operation::ClearLayerPauses),
            Some("--start-gcode") => {
                let raw = text(&mut args, "--start-gcode TEXT|@FILE")?;
                operations.push(Operation::SetCustomStartGcode(load_custom_gcode_arg(&raw)?));
            }
            Some("--end-gcode") => {
                let raw = text(&mut args, "--end-gcode TEXT|@FILE")?;
                operations.push(Operation::SetCustomEndGcode(load_custom_gcode_arg(&raw)?));
            }
            Some("--clear-custom-gcode") => operations.push(Operation::ClearCustomGcode),
            Some("--filament-cost-per-kg") => {
                let raw = text(&mut args, "--filament-cost-per-kg USD|none")?;
                let cost = if raw.eq_ignore_ascii_case("none") || raw.eq_ignore_ascii_case("off") {
                    None
                } else {
                    let parsed: f64 = raw.parse().map_err(|_| {
                        format!(
                            "invalid --filament-cost-per-kg value {raw:?}: expected non-negative USD/kg or 'none'"
                        )
                    })?;
                    if !parsed.is_finite() || !(0.0..=100_000.0).contains(&parsed) {
                        return Err(
                            "--filament-cost-per-kg must be finite and in 0..=100000 USD".into(),
                        );
                    }
                    Some(parsed)
                };
                operations.push(Operation::SetFilamentCostPerKg(cost));
            }
            Some("--add") => {
                let id = DefinitionId::parse(text(&mut args, "--add")?)?;
                let pose: RigidPoseMm = serde_json::from_str(&text(&mut args, "--add pose")?)?;
                operations.push(Operation::Add(id, pose));
            }
            Some("--pose") => {
                let id = OccurrenceId::new(text(&mut args, "--pose")?.parse()?)?;
                let pose: RigidPoseMm = serde_json::from_str(&text(&mut args, "--pose pose")?)?;
                operations.push(Operation::Pose(id, pose));
            }
            Some("--remove") => operations.push(Operation::Remove(OccurrenceId::new(
                text(&mut args, "--remove")?.parse()?,
            )?)),
            Some("--storage-stats") => operations.push(Operation::StorageMaintenance(
                StorageMaintenanceAction::Stats,
                None,
            )),
            Some("--collect-unreachable") => operations.push(Operation::StorageMaintenance(
                StorageMaintenanceAction::CollectUnreachable,
                None,
            )),
            Some("--compact-to") => operations.push(Operation::StorageMaintenance(
                StorageMaintenanceAction::CompactToNew,
                Some(path(&mut args, "--compact-to")?),
            )),
            Some("--undo") => operations.push(Operation::Undo),
            Some("--redo") => operations.push(Operation::Redo),
            Some("--save") => operations.push(Operation::Save(None)),
            Some("--save-as") => {
                operations.push(Operation::Save(Some(path(&mut args, "--save-as")?)))
            }
            _ => return Err(format!("unrecognized project argument {arg:?}").into()),
        }
        if operations.len() > 256 {
            return Err("project workflow exceeds 256 operations".into());
        }
    }
    let mut defaults_ops = 0;
    for operation in &mut operations {
        if let Operation::ReloadDefinition {
            confirm_ambiguous: confirm,
            ..
        } = operation
        {
            *confirm = confirm_ambiguous;
        }
        if let Operation::ProposeOrientations(_, axis) | Operation::OrientGoal(_, _, axis) =
            operation
        {
            *axis = load_axis_local;
        }
        if let Operation::SendToPrinter {
            target,
            filename,
            timeout_seconds,
        } = operation
        {
            *timeout_seconds = send_timeout_seconds;
            if let Some(name) = &send_filename {
                *filename = name.clone();
            }
            match target {
                spiling_contracts::native::PrinterDeliveryTarget::Moonraker {
                    target: m,
                    api_key,
                } => {
                    m.start_print = send_start_print;
                    *api_key = moonraker_api_key
                        .clone()
                        .or_else(|| env::var("SPILING_MOONRAKER_API_KEY").ok())
                        .filter(|k| !k.is_empty());
                }
                spiling_contracts::native::PrinterDeliveryTarget::BambuLan {
                    target: b,
                    access_code,
                } => {
                    b.ftps_port = bambu_ftps_port;
                    b.mqtt_port = bambu_mqtt_port;
                    b.start_print = send_start_print;
                    let code = bambu_access_code
                        .clone()
                        .or_else(|| env::var("SPILING_BAMBU_ACCESS_CODE").ok())
                        .ok_or(
                            "--send-bambu-lan requires --access-code <code|env:VAR> or SPILING_BAMBU_ACCESS_CODE",
                        )?;
                    *access_code = code;
                }
                spiling_contracts::native::PrinterDeliveryTarget::PrusaLink {
                    target: p,
                    api_key,
                } => {
                    p.storage = prusalink_storage.clone();
                    p.start_print = send_start_print;
                    let key = moonraker_api_key
                        .clone()
                        .or_else(|| env::var("SPILING_PRUSALINK_API_KEY").ok())
                        .ok_or(
                            "--send-prusalink requires --api-key <key|env:VAR> or SPILING_PRUSALINK_API_KEY",
                        )?;
                    *api_key = key;
                }
                spiling_contracts::native::PrinterDeliveryTarget::OctoPrint {
                    target: o,
                    api_key,
                } => {
                    o.start_print = send_start_print;
                    let key = moonraker_api_key
                        .clone()
                        .or_else(|| env::var("SPILING_OCTOPRINT_API_KEY").ok())
                        .ok_or(
                            "--send-octoprint requires --api-key <key|env:VAR> or SPILING_OCTOPRINT_API_KEY",
                        )?;
                    *api_key = key;
                }
            }
        }
        if let Operation::Defaults(_, q, s, si, p) = operation {
            defaults_ops += 1;
            *q = quality.unwrap_or(QualityPreset::Standard);
            *s = supports;
            *si = support_interface.clone();
            *p = priority.unwrap_or(PrintPriority::Balanced);
        }
    }
    if defaults_ops == 0
        && (quality.is_some()
            || priority.is_some()
            || supports.is_some()
            || support_interface.is_some())
    {
        return Err(
            "--quality, --priority, --supports and --support-interface-material apply to --material"
                .into(),
        );
    }
    if read_only
        && (matches!(mode.as_str(), "create" | "edit" | "save")
            || operations.iter().any(|operation| {
                !matches!(
                    operation,
                    Operation::PrepareLayout(_)
                        | Operation::ReloadDefinition {
                            preview_only: true,
                            ..
                        }
                        | Operation::ProposeOrientations(..)
                        | Operation::SendToPrinter { .. }
                        | Operation::Analysis(analysis::Action::Run(..))
                        | Operation::Analysis(analysis::Action::Return(..))
                        | Operation::Analysis(analysis::Action::Saved(..))
                        | Operation::Plate(plates::Action::Select(_))
                        | Operation::LibraryLocation(_)
                        | Operation::CheckInteriorDefault
                        | Operation::EvaluateAlternative(_)
                        | Operation::EvaluateOption(_)
                        | Operation::ListOptions
                        | Operation::GetOption(_)
                        | Operation::ProjectMaterials
                        | Operation::ListPrinters
                        | Operation::ListMaterials
                        | Operation::ProjectRecipes
                        | Operation::RecipeInspect(_)
                        | Operation::RecipeSave(_)
                        | Operation::StorageMaintenance(StorageMaintenanceAction::Stats, None)
                        | Operation::MaterialReview(_)
                        | Operation::MaterialSearch(_)
                        | Operation::MaterialPage(_)
                        | Operation::Preflight
                        | Operation::Verify
                        | Operation::ExportManufacturing
                        | Operation::ExportReplay
                        | Operation::ExportSurfaceImage(_)
                        | Operation::ProcessResolve(_)
                        | Operation::StockMatch(_)
                        | Operation::AppearanceCompare
                        | Operation::AppearanceReport
                        | Operation::OpticalCompare
                        | Operation::OpticalReport
                )
            }))
    {
        return Err(
            "read-only inspection cannot contain authoring, compile or save operations".into(),
        );
    }
    if read_only
        && let Some(verify_index) = operations
            .windows(2)
            .position(|pair| matches!(pair, [Operation::Verify, Operation::ExportManufacturing]))
    {
        operations[verify_index + 1] = Operation::VerifyAndExportManufacturing;
        operations.remove(verify_index);
    }
    if mode == "create" {
        if operations
            .iter()
            .any(|operation| matches!(operation, Operation::Save(Some(_))))
        {
            return Err("create uses its PATH destination, not --save-as".into());
        }
        // First checkpoint attaches the destination; later saves use its held writer lock.
        let first_save = operations
            .iter_mut()
            .find(|operation| matches!(operation, Operation::Save(_)));
        match first_save {
            Some(Operation::Save(target_slot)) if target_slot.is_none() => {
                *target_slot = Some(target.clone())
            }
            Some(_) => return Err("create uses its PATH destination, not --save-as".into()),
            None => operations.push(Operation::Save(Some(target.clone()))),
        }
    }
    if matches!(mode.as_str(), "create" | "edit" | "save")
        && !matches!(operations.last(), Some(Operation::Save(_)))
    {
        operations.push(Operation::Save(None));
    }
    Ok(Some(Options {
        command: Command::Project {
            workflow: Workflow {
                mode,
                path: target,
                read_only,
                operations,
                inspections,
            },
            plane,
            output,
            manufacturing_output,
            replay_output,
            surface_image_output,
            appearance_report_output,
            optical_report_output,
        },
        engine: engine.unwrap_or(
            env::current_exe()?
                .with_file_name(format!("spiling-engine{}", env::consts::EXE_SUFFIX)),
        ),
        store,
    }))
}
async fn info(client: &mut EngineClient) -> Result<ProjectInfo, Error> {
    match client
        .project(ProjectCommand::Get {
            session_id: client.hello().session_id.clone(),
        })
        .await?
    {
        ProjectResponse::Status { info } => Ok(info),
        _ => Err("unexpected project status response".into()),
    }
}
async fn project_recipes(
    client: &mut EngineClient,
) -> Result<Vec<spiling_contracts::library::RecipeSummary>, Error> {
    let revision = info(client).await?.revision;
    let session_id = client.hello().session_id.clone();
    let mut rows = Vec::new();
    let mut offset = 0;
    loop {
        match client
            .project(ProjectCommand::ListRecipes {
                session_id: session_id.clone(),
                base_revision: revision,
                offset,
            })
            .await?
        {
            ProjectResponse::Recipes {
                entries,
                next_offset,
                ..
            } => {
                rows.extend(entries);
                if let Some(next) = next_offset {
                    offset = next;
                } else {
                    break;
                }
            }
            ProjectResponse::Error { error } => return Err(error.into()),
            _ => return Err("expected project recipes".into()),
        }
    }
    Ok(rows)
}
async fn project_recipe(
    client: &mut EngineClient,
    id: &str,
) -> Result<spiling_contracts::library::RecipeTransfer, Error> {
    let reference = project_recipes(client)
        .await?
        .into_iter()
        .find(|r| r.reference.id.0 == id)
        .ok_or("project recipe absent")?
        .reference;
    let revision = info(client).await?.revision;
    match client
        .project(ProjectCommand::GetRecipe {
            session_id: client.hello().session_id.clone(),
            base_revision: revision,
            reference,
        })
        .await?
    {
        ProjectResponse::Recipe { transfer } => Ok(transfer),
        ProjectResponse::Error { error } => Err(error.into()),
        _ => Err("expected complete project recipe".into()),
    }
}
async fn project_materials(
    client: &mut EngineClient,
) -> Result<Vec<spiling_contracts::library::LibraryFilamentSummary>, Error> {
    let session_id = client.hello().session_id.clone();
    let base_revision = info(client).await?.revision;
    let mut offset = 0;
    let mut rows = Vec::new();
    loop {
        match client
            .project(ProjectCommand::ListFilaments {
                session_id: session_id.clone(),
                base_revision,
                offset,
            })
            .await?
        {
            ProjectResponse::Filaments {
                entries,
                next_offset,
                ..
            } => {
                rows.extend(entries);
                if let Some(next) = next_offset {
                    offset = next;
                } else {
                    break;
                }
            }
            ProjectResponse::Error { error } => {
                return Err(spiling_engine_client::ClientError::Project(error).into());
            }
            _ => return Err("expected project materials".into()),
        }
    }
    Ok(rows)
}
async fn complete(client: &mut EngineClient, response: ProjectResponse) -> Result<(), Error> {
    match response {
        ProjectResponse::ManufacturingOption { .. }
        | ProjectResponse::Filaments { .. }
        | ProjectResponse::Recipe { .. }
        | ProjectResponse::Recipes { .. }
        | ProjectResponse::Filament { .. } => {
            Err("unexpected material query response to project edit".into())
        }
        ProjectResponse::SceneChanged { .. } | ProjectResponse::Status { .. } => Ok(()),
        ProjectResponse::OperationAccepted { operation } => {
            let session = client.hello().session_id.clone();
            match geometry::wait_operation(client, &session, operation).await? {
                JobResult::Scene { .. } | JobResult::ProjectSaved { .. } => Ok(()),
                _ => Err("unexpected project job result".into()),
            }
        }
        ProjectResponse::Error { error } => {
            Err(spiling_engine_client::ClientError::Project(error).into())
        }
    }
}
async fn process_scope(
    client: &mut EngineClient,
    occurrence_id: OccurrenceId,
    kind: SurfaceScopeKind,
) -> Result<SurfaceScope, Error> {
    let session = client.hello().session_id.clone();
    let summary = geometry::scene(client, &session).await?;
    let (_, occurrences) = geometry::records(client, &summary).await?;
    let occurrence = occurrences
        .into_iter()
        .find(|row| row.occurrence_id == occurrence_id)
        .ok_or("process target occurrence is not in the current project")?;
    Ok(match kind {
        SurfaceScopeKind::Definition => SurfaceScope::Definition {
            definition_id: occurrence.definition_id,
        },
        SurfaceScopeKind::Occurrence => SurfaceScope::Occurrence {
            occurrence_id,
            expected_definition_id: occurrence.definition_id,
        },
    })
}
async fn manufacturing_status(
    client: &mut EngineClient,
    include_intent: bool,
) -> Result<serde_json::Value, Error> {
    let current_layout = info(client).await?.layout_id;
    match client
        .manufacturing(ManufacturingCommand::Get {
            layout_id: current_layout.clone(),
            session_id: client.hello().session_id.clone(),
        })
        .await?
    {
        ManufacturingResponse::Status {
            info,
            context_hash,
            intent,
            artifact,
            ..
        } => {
            let mut status = serde_json::json!({
                "artifact": artifact, "current_revision": info.revision,
                "context_hash": context_hash,
                "software_only": true, "not_machine_ready": true
            });
            // Ordered history retains artifact evidence, not 256 copies of the profile.
            if include_intent {
                status["intent"] = serde_json::to_value(intent)?;
            } else {
                status["intent_present"] = serde_json::json!(intent.is_some());
            }
            Ok(status)
        }
        ManufacturingResponse::Error { error } => {
            Err(spiling_engine_client::ClientError::Manufacturing(error).into())
        }
        _ => Err("unexpected manufacturing status response".into()),
    }
}
struct FreshInspection {
    record: ManufacturingArtifactRecord,
    report: VerificationReport,
    resource: ArtifactView,
    provenance: ManufacturingInspectionProvenance,
    replay_display: Option<ReplayDisplayDescriptor>,
    delivery_package: Option<spiling_contracts::manufacturing::DeliveryPackageDescriptor>,
}
async fn verify(
    client: &mut EngineClient,
    output: VerificationOutput,
) -> Result<FreshInspection, Error> {
    let session = client.hello().session_id.clone();
    let captured = info(client).await?;
    let base_revision = captured.revision;
    let current_layout = captured.layout_id;
    match client
        .manufacturing(ManufacturingCommand::Inspect {
            layout_id: current_layout.clone(),
            session_id: session.clone(),
            base_revision,
            output,
        })
        .await?
    {
        ManufacturingResponse::Verified {
            record,
            report,
            resource,
            provenance,
            replay_display,
            delivery_package,
        } => Ok(FreshInspection {
            record,
            report,
            resource,
            provenance,
            replay_display,
            delivery_package,
        }),
        ManufacturingResponse::OperationAccepted { operation } => {
            match geometry::wait_operation(client, &session, operation).await? {
                JobResult::ManufacturingVerified {
                    record,
                    report,
                    resource,
                    provenance,
                    replay_display,
                    delivery_package,
                } => Ok(FreshInspection {
                    record,
                    report,
                    resource,
                    provenance,
                    replay_display,
                    delivery_package,
                }),
                _ => Err("unexpected manufacturing verification job result".into()),
            }
        }
        ManufacturingResponse::Error { error } => {
            Err(spiling_engine_client::ClientError::Manufacturing(error).into())
        }
        _ => Err("unexpected manufacturing verification response".into()),
    }
}

async fn preflight(client: &mut EngineClient) -> Result<PreflightReport, Error> {
    let session = client.hello().session_id.clone();
    let captured = info(client).await?;
    let base_revision = captured.revision;
    let current_layout = captured.layout_id;
    match client
        .manufacturing(ManufacturingCommand::Preflight {
            layout_id: current_layout.clone(),
            session_id: session.clone(),
            base_revision,
        })
        .await?
    {
        ManufacturingResponse::Preflight { report } => Ok(report),
        ManufacturingResponse::OperationAccepted { operation } => {
            match geometry::wait_operation(client, &session, operation).await? {
                JobResult::ManufacturingPreflight { report } => Ok(report),
                _ => Err("unexpected manufacturing preflight job result".into()),
            }
        }
        ManufacturingResponse::Error { error } => {
            Err(spiling_engine_client::ClientError::Manufacturing(error).into())
        }
        _ => Err("unexpected manufacturing preflight response".into()),
    }
}

pub struct Outputs<'a> {
    pub geometry: Option<&'a mut OutputDirectory>,
    pub manufacturing: Option<&'a mut OutputDirectory>,
    pub replay: Option<&'a mut OutputFile>,
    pub surface_image: Option<&'a mut OutputFile>,
    pub appearance_report: Option<&'a mut OutputFile>,
    pub optical_report: Option<&'a mut OutputFile>,
}

pub async fn run(
    client: &mut EngineClient,
    workflow: Workflow,
    plane: Option<PlaneMm>,
    outputs: Outputs<'_>,
) -> Result<serde_json::Value, Error> {
    match Box::pin(execute(client, workflow, plane, outputs)).await {
        Ok(report) => Ok(report),
        Err(error)
            if matches!(
                error.downcast_ref::<spiling_engine_client::ClientError>(),
                Some(spiling_engine_client::ClientError::Manufacturing(_))
            ) =>
        {
            let project = info(client).await?;
            let manufacturing = manufacturing_status(client, true).await?;
            Err(Box::new(ManufacturingFailure {
                error,
                project,
                manufacturing,
            }))
        }
        Err(error) => Err(error),
    }
}
async fn execute(
    client: &mut EngineClient,
    workflow: Workflow,
    plane: Option<PlaneMm>,
    outputs: Outputs<'_>,
) -> Result<serde_json::Value, Error> {
    let Outputs {
        geometry: output,
        manufacturing: mut manufacturing_output,
        replay: mut replay_output,
        surface_image: mut surface_image_output,
        appearance_report: mut appearance_report_output,
        optical_report: mut optical_report_output,
    } = outputs;
    let display_demand = if output.is_some() {
        spiling_contracts::geometry::SourceDisplayDemand::Preview
    } else {
        spiling_contracts::geometry::SourceDisplayDemand::None
    };
    if workflow.mode == "list" {
        let mut listings = Vec::new();
        for operation in workflow.operations {
            listings.push(match operation {
                Operation::ListPrinters => defaults::list_printers(client).await?,
                Operation::ListMaterials => defaults::list_materials(client, false).await?,
                _ => return Err("listing accepts only --list-printers and --list-materials".into()),
            });
        }
        return Ok(serde_json::json!({"command":"project","mode":"list","listings":listings}));
    }
    let session = client.hello().session_id.clone();
    let mut attachment = (workflow.mode != "create").then(|| workflow.path.clone());
    let mut hardware_selection: Option<spiling_contracts::hardware::LocalProjectHardwareBinding> =
        None;
    let mut hardware_association = None;
    let summary = geometry::scene(client, &session).await?;
    let response = if workflow.mode == "create" {
        client
            .project(ProjectCommand::New {
                session_id: session.clone(),
                base_revision: summary.revision,
                discard_changes: false,
            })
            .await?
    } else {
        client
            .project(ProjectCommand::Open {
                display: display_demand,
                session_id: session.clone(),
                base_revision: summary.revision,
                path: workflow.path.clone(),
                read_only: workflow.read_only,
                recover_previous: workflow.mode == "recover",
                discard_changes: false,
            })
            .await?
    };
    complete(client, response).await?;
    let mut history = vec![serde_json::json!({
        "operation": workflow.mode,
        "project": info(client).await?,
        "manufacturing": manufacturing_status(client, false).await?
    })];
    let mut verification = None;
    let mut alternative_evaluation: Option<ManufacturingAlternativeEvaluation> = None;
    let mut layout_proposal: Option<LayoutProposal> = None;
    let mut layout_evidence = vec![];
    let mut option_evidence = Vec::new();
    let mut export_evidence = None;
    let mut replay_evidence = None;
    let mut image_evidence = None;
    let mut process_inspections = Vec::new();
    let mut preflight_report = None;
    let mut material_review: Option<MaterialReviewReport> = None;
    let mut material_request: Option<MaterialReviewRequest> = None;
    let mut appearance_comparison: Option<(
        ProjectRevision,
        AppearanceReportRecord,
        AppearanceReport,
    )> = None;
    let mut appearance_evidence = Vec::new();
    let mut optical_comparison: Option<(ProjectRevision, OpticalReportRecord, OpticalReport)> =
        None;
    let mut optical_evidence = Vec::new();
    let mut stock_comparison: Option<(
        ProjectId,
        ProjectRevision,
        spiling_contracts::stock::StockMatchReport,
    )> = None;
    let mut stock_saved = None;
    let mut stock_evidence = Vec::new();
    let defaults_requested = workflow
        .operations
        .iter()
        .any(|operation| matches!(operation, Operation::Defaults(..)));
    for operation in workflow.operations {
        let mut operation_started = std::time::Instant::now();
        let mut grouped_verify_elapsed = None;
        let current_layout = info(client).await?.layout_id;
        let base_revision = geometry::scene(client, &session).await?.revision;
        let label;
        let mut process_resolution = None;
        let mut storage_maintenance = None;
        match operation {
            Operation::Analysis(action) => {
                let result = analysis::execute(client, &session, action).await?;
                label = if result.is_some() {
                    "analysis_equilibrium"
                } else {
                    "analysis_edit"
                };
                if let Some(result) = result {
                    history
                        .push(serde_json::json!({"step":"analysis_equilibrium","result":result}));
                }
            }
            Operation::EvaluateAlternative(_)
            | Operation::EvaluateOption(_)
            | Operation::CheckInteriorDefault => {
                label = "evaluate_alternative";
                let ManufacturingResponse::Status {
                    info: captured,
                    context_hash,
                    interior_opportunity,
                    ..
                } = client
                    .manufacturing(ManufacturingCommand::Get {
                        layout_id: current_layout.clone(),
                        session_id: session.clone(),
                    })
                    .await?
                else {
                    return Err("expected checked Current context".into());
                };
                let (command, expected_intent, expected_context_hash, expected_policy) =
                    if matches!(operation, Operation::CheckInteriorDefault) {
                        let opportunity = interior_opportunity.ok_or(
                            "no retained interior policy needs reassessment in this context",
                        )?;
                        (
                            ManufacturingCommand::EvaluateInteriorPolicy {
                                layout_id: current_layout.clone(),
                                session_id: session.clone(),
                                base_revision: captured.revision,
                                opportunity: opportunity.clone(),
                            },
                            None,
                            context_hash,
                            Some(opportunity),
                        )
                    } else {
                        let (intent, expected_context_hash) = match operation {
                            Operation::EvaluateAlternative(intent) => (intent, context_hash),
                            Operation::EvaluateOption(id) => {
                                let ProjectResponse::ManufacturingOption { option } = client
                                    .project(ProjectCommand::GetManufacturingOption {
                                        layout_id: current_layout.clone(),
                                        session_id: session.clone(),
                                        base_revision: captured.revision,
                                        id,
                                    })
                                    .await?
                                else {
                                    return Err("expected retained manufacturing option".into());
                                };
                                (option.intent, option.context_hash)
                            }
                            _ => unreachable!(),
                        };
                        (
                            ManufacturingCommand::EvaluateAlternative {
                                layout_id: current_layout.clone(),
                                session_id: session.clone(),
                                base_revision: captured.revision,
                                expected_context_hash: expected_context_hash.clone(),
                                intent: intent.clone(),
                            },
                            Some(intent),
                            expected_context_hash,
                            None,
                        )
                    };
                let ManufacturingResponse::OperationAccepted { operation } =
                    client.manufacturing(command).await?
                else {
                    return Err("expected alternative evaluation operation".into());
                };
                let JobResult::ManufacturingAlternativeEvaluated { evaluation } =
                    geometry::wait_operation(client, &session, operation).await?
                else {
                    return Err("unexpected alternative job result".into());
                };
                if evaluation.project_id != captured.project_id
                    || evaluation.captured_revision != captured.revision
                    || evaluation.context_hash != expected_context_hash
                    || expected_intent
                        .as_ref()
                        .is_some_and(|intent| evaluation.intent != *intent)
                    || evaluation.interior_policy.as_ref().map(|a| &a.opportunity)
                        != expected_policy.as_ref()
                {
                    return Err("alternative evaluation capture mismatch".into());
                }
                let bundle = client
                    .fetch_manufacturing_bundle(&evaluation.record, &evaluation.resource)
                    .await?;
                if bundle.provenance.intent != *evaluation.intent
                    || bundle.provenance.project_id != evaluation.project_id
                    || bundle.provenance.input_revision != evaluation.captured_revision
                {
                    return Err("alternative bundle input mismatch".into());
                }
                if let Some(assessment) = evaluation.interior_policy.as_deref() {
                    let selection = bundle
                        .plan
                        .interior_selection
                        .as_deref()
                        .ok_or("policy bundle omitted construction assessment")?;
                    if InteriorPolicyAssessment::from_selection(
                        assessment.opportunity.clone(),
                        selection,
                    )? != *assessment
                    {
                        return Err("policy assessment differs from checked bundle".into());
                    }
                }
                client
                    .fetch_replay_display(&evaluation.record, &evaluation.replay_display)
                    .await?;
                if info(client).await? != captured {
                    return Err("alternative evaluation changed Current".into());
                }
                alternative_evaluation = Some(evaluation);
            }
            Operation::ListOptions => {
                label = "manufacturing_options";
                option_evidence.push(serde_json::json!({"operation": label, "options":info(client).await?.manufacturing_options}));
            }
            Operation::GetOption(id) => {
                label = "get_manufacturing_option";
                let base_revision = info(client).await?.revision;
                let ProjectResponse::ManufacturingOption { option } = client
                    .project(ProjectCommand::GetManufacturingOption {
                        layout_id: current_layout.clone(),
                        session_id: session.clone(),
                        base_revision,
                        id,
                    })
                    .await?
                else {
                    return Err("expected manufacturing option".into());
                };
                option_evidence.push(serde_json::json!({"operation": label, "option": option}));
            }
            Operation::KeepOption(name) => {
                label = "retain_manufacturing_option";
                let evaluation = alternative_evaluation.as_ref().ok_or(
                    "--keep-option requires a successful preceding --evaluate or --compare-option",
                )?;
                let captured = info(client).await?;
                if captured.project_id != evaluation.project_id
                    || captured.revision != evaluation.captured_revision
                {
                    return Err("evaluation is stale; evaluate again before keeping".into());
                }
                let option = ManufacturingOption::new(
                    name,
                    evaluation.context_hash.clone(),
                    evaluation.intent.clone(),
                )?;
                let response = client
                    .project(ProjectCommand::RetainManufacturingOption {
                        layout_id: current_layout.clone(),
                        session_id: session.clone(),
                        base_revision: captured.revision,
                        option,
                    })
                    .await?;
                complete(client, response).await?;
            }
            Operation::RemoveOption(id) => {
                label = "remove_manufacturing_option";
                let base_revision = info(client).await?.revision;
                let response = client
                    .project(ProjectCommand::RemoveManufacturingOption {
                        layout_id: current_layout.clone(),
                        session_id: session.clone(),
                        base_revision,
                        id,
                    })
                    .await?;
                complete(client, response).await?;
            }
            Operation::ApplyOption(id) => {
                label = "apply_manufacturing_option";
                let base_revision = info(client).await?.revision;
                let response = client
                    .project(ProjectCommand::ApplyManufacturingOption {
                        layout_id: current_layout.clone(),
                        session_id: session.clone(),
                        base_revision,
                        id,
                    })
                    .await?;
                complete(client, response).await?;
            }
            Operation::StockMatch(query) => {
                label = "stock_match";
                let captured = info(client).await?;
                let ProjectResponse::OperationAccepted { operation } = client
                    .project(ProjectCommand::MatchStock {
                        session_id: session.clone(),
                        base_revision: captured.revision,
                        query: query.clone(),
                    })
                    .await?
                else {
                    return Err("stock search did not return an operation".into());
                };
                let JobResult::StockMatched {
                    project_id,
                    captured_revision,
                    record,
                    resource,
                } = geometry::wait_operation(client, &session, operation).await?
                else {
                    return Err("stock search result missing".into());
                };
                if project_id != captured.project_id || captured_revision != captured.revision {
                    return Err("stock search project capture differs".into());
                }
                let report = client.rpc().fetch_stock_report(&record, &resource).await?;
                if report.query != query {
                    return Err("stock search query differs".into());
                }
                stock_evidence.push(serde_json::to_value(&report)?);
                stock_comparison = Some((project_id, captured_revision, report));
                stock_saved = None;
            }
            Operation::StockKeepPair(index, name) => {
                label = "stock_keep_recipe";
                let captured = info(client).await?;
                let (project, revision, report) = stock_comparison
                    .as_ref()
                    .ok_or("search stock before keeping a recipe")?;
                if project != &captured.project_id || *revision != captured.revision {
                    return Err("stock results are stale; search again".into());
                }
                let pair = report
                    .pairs
                    .get(index)
                    .ok_or("stock recipe index is absent")?;
                let mut filaments = Vec::with_capacity(2);
                for n in pair.candidates {
                    filaments.push(
                        client
                            .rpc()
                            .stock_filament(report, usize::from(n), &session, *revision)
                            .await?,
                    );
                }
                let transfer = report.recipe(
                    index,
                    spiling_contracts::library::RecipeId(uuid::Uuid::new_v4().to_string()),
                    name,
                    filaments,
                )?;
                stock_saved = Some((
                    transfer.recipe.reference(),
                    spiling_contracts::library::RecipeStudyContext {
                        patch: report.query.patch,
                        cycle_origin_z_mm: report.query.patch.origin_mm[2],
                    },
                ));
                let response = client
                    .project(ProjectCommand::PutRecipe {
                        session_id: session.clone(),
                        base_revision: *revision,
                        transfer,
                        expected: None,
                    })
                    .await?;
                complete(client, response).await?;
            }
            Operation::StockKeepSingle(index) => {
                label = "stock_keep_filament";
                let captured = info(client).await?;
                let (project, revision, report) = stock_comparison
                    .as_ref()
                    .ok_or("search stock before keeping a filament")?;
                if project != &captured.project_id || *revision != captured.revision {
                    return Err("stock results are stale; search again".into());
                }
                let single = report
                    .singles
                    .get(index)
                    .ok_or("stock filament index is absent")?;
                let candidate = &report.candidates[usize::from(single.candidate)];
                let filament = client
                    .rpc()
                    .stock_filament(report, usize::from(single.candidate), &session, *revision)
                    .await?;
                if !candidate.in_project {
                    let origin = report.library.as_ref().map(|l| {
                        spiling_contracts::library::LibraryOrigin {
                            library_id: l.id.clone(),
                            filament: filament.reference.clone(),
                        }
                    });
                    let response = client
                        .project(ProjectCommand::PutFilament {
                            session_id: session.clone(),
                            base_revision: *revision,
                            revision: filament,
                            expected: None,
                            origin,
                        })
                        .await?;
                    complete(client, response).await?;
                }
            }
            Operation::StockStudy => {
                label = "stock_study";
                let (reference, context) = stock_saved
                    .clone()
                    .ok_or("keep a stock recipe before opening its study")?;
                let revision = info(client).await?.revision;
                let response = client
                    .project(ProjectCommand::LoadRecipeStudy {
                        session_id: session.clone(),
                        base_revision: revision,
                        reference,
                        context,
                    })
                    .await?;
                complete(client, response).await?;
            }
            Operation::LibraryLocation(path) => {
                label = "library_location";
                client.rpc().library_set_location(path).await?;
            }
            Operation::ProjectRecipes => {
                label = "project_recipes";
                history.push(
                    serde_json::json!({"step": label, "entries": project_recipes(client).await?}),
                );
            }
            Operation::RecipeInspect(id) => {
                label = "recipe_inspect";
                history.push(serde_json::json!({"step": label, "transfer": project_recipe(client, &id).await?}));
            }
            Operation::RecipeImport(transfer) => {
                label = "recipe_import";
                let base_revision = info(client).await?.revision;
                let response = client
                    .project(ProjectCommand::PutRecipe {
                        session_id: session.clone(),
                        base_revision,
                        transfer,
                        expected: None,
                    })
                    .await?;
                complete(client, response).await?;
            }
            Operation::RecipeUse(id) => {
                use spiling_contracts::library::*;
                label = "recipe_use";
                let identity = client
                    .rpc()
                    .library_status()
                    .await?
                    .identity
                    .ok_or("My library is empty")?;
                let mut query = LibraryRecipeQuery {
                    expected: Some(identity.clone()),
                    ..Default::default()
                };
                let reference = loop {
                    let page = client.rpc().library_recipes(&query).await?;
                    if let Some(row) = page.entries.into_iter().find(|r| r.reference.id.0 == id) {
                        break row.reference;
                    }
                    if let Some(offset) = page.next_offset {
                        query.offset = offset;
                    } else {
                        return Err("recipe absent from My library".into());
                    }
                };
                let transfer = client
                    .rpc()
                    .library_recipe(&identity.id, &reference)
                    .await?;
                let base_revision = info(client).await?.revision;
                let response = client
                    .project(ProjectCommand::PutRecipe {
                        session_id: session.clone(),
                        base_revision,
                        transfer,
                        expected: None,
                    })
                    .await?;
                complete(client, response).await?;
            }
            Operation::RecipeStudy(id, context) => {
                label = "recipe_study";
                let transfer = project_recipe(client, &id).await?;
                let base_revision = info(client).await?.revision;
                let response = client
                    .project(ProjectCommand::LoadRecipeStudy {
                        session_id: session.clone(),
                        base_revision,
                        reference: transfer.recipe.reference(),
                        context,
                    })
                    .await?;
                complete(client, response).await?;
            }
            Operation::RecipeCapture(name, ingredients) => {
                label = "recipe_capture";
                let base_revision = info(client).await?.revision;
                let response = client
                    .project(ProjectCommand::CaptureRecipe {
                        session_id: session.clone(),
                        base_revision,
                        id: spiling_contracts::library::RecipeId(uuid::Uuid::new_v4().to_string()),
                        name,
                        ingredients,
                        expected: None,
                    })
                    .await?;
                complete(client, response).await?;
            }
            Operation::RecipeSave(id) => {
                use spiling_contracts::library::*;
                label = "recipe_save";
                let mut transfer = project_recipe(client, &id).await?;
                transfer.recipe.id = RecipeId(uuid::Uuid::new_v4().to_string());
                let status = client.rpc().library_status().await?;
                let request = LibraryWrite {
                    library_id: status.identity.as_ref().map(|i| i.id.clone()),
                    base_revision: status.identity.as_ref().map_or(0, |i| i.revision),
                    request_id: uuid::Uuid::new_v4().to_string(),
                    mutation: LibraryMutation::PutRecipe {
                        transfer: transfer.clone(),
                        expected: None,
                    },
                };
                history.push(serde_json::json!({"step":"recipe_save_request", "request": request}));
                // Retain the exact authorized request if publication becomes uncertain.
                let receipt = client.rpc().library_write(&request).await.map_err(|e| {
                    format!(
                        "{e}; resolve original request {}",
                        serde_json::to_string(&request).unwrap_or_default()
                    )
                })?;
                history.push(serde_json::json!({"step":label, "reference": transfer.recipe.reference(), "receipt":receipt}));
                if receipt.publication != LibraryPublication::Confirmed {
                    return Err(format!(
                        "recipe publication uncertain; resolve original request {}",
                        serde_json::to_string(&request)?
                    )
                    .into());
                }
            }
            Operation::ProjectMaterials => {
                label = "project_materials";
                let rows = project_materials(client).await?;
                history.push(serde_json::json!({"step":"project_materials","entries":rows}));
            }
            Operation::UseLibraryFilament(id) => {
                use spiling_contracts::library::*;
                label = "library_use";
                let status = client.rpc().library_status().await?;
                let identity = status.identity.ok_or("My library is empty")?;
                let mut query = LibraryFilamentQuery {
                    expected: Some(identity.clone()),
                    ..Default::default()
                };
                let reference = loop {
                    let page = client.rpc().library_filaments(&query).await?;
                    if let Some(row) = page
                        .entries
                        .into_iter()
                        .find(|r| r.entry.current.id.0 == id)
                    {
                        break row.entry.current;
                    }
                    if let Some(offset) = page.next_offset {
                        query.offset = offset;
                    } else {
                        return Err("filament is absent from My library".into());
                    }
                };
                let revision = client
                    .rpc()
                    .library_filament(&identity.id, &reference)
                    .await?;
                let rows = project_materials(client).await?;
                let expected = rows
                    .iter()
                    .find(|r| r.entry.current.id == reference.id)
                    .map(|r| r.entry.current.revision.clone());
                let base_revision = info(client).await?.revision;
                let response = client
                    .project(ProjectCommand::PutFilament {
                        session_id: session.clone(),
                        base_revision,
                        revision,
                        origin: Some(LibraryOrigin {
                            library_id: identity.id,
                            filament: reference,
                        }),
                        expected,
                    })
                    .await?;
                complete(client, response).await?;
            }
            Operation::ProjectMaterialProfile(id, profile_id, profile_revision, setup) => {
                label = "project_material_profile";
                let rows = project_materials(client).await?;
                let entry = rows
                    .iter()
                    .find(|r| r.entry.current.id.0 == id)
                    .ok_or("filament is not captured in Project")?;
                let base_revision = info(client).await?.revision;
                let ProjectResponse::Filament { revision } = client
                    .project(ProjectCommand::GetFilament {
                        session_id: session.clone(),
                        base_revision,
                        reference: entry.entry.current.clone(),
                    })
                    .await?
                else {
                    return Err("expected project filament".into());
                };
                let display_srgb = revision.definition.declared_display_srgb();
                let cost_per_kg_usd = revision.definition.declaration.cost_per_kg_usd;
                let profile = revision
                    .definition
                    .profiles
                    .into_iter()
                    .find(|p| p.id == profile_id && p.revision == profile_revision)
                    .ok_or("profile is not captured in this project material")?;
                let selection = MaterialProfileSelection {
                    profile,
                    setup,
                    overrides: MaterialProfileOverrides {
                        nozzle_temperature_c: None,
                        bed_temperature_c: None,
                        print_speed_mm_s: None,
                        flow_multiplier: None,
                        process: None,
                        first_layer_nozzle_temperature_c: None,
                        first_layer_bed_temperature_c: None,
                    },
                    display_srgb,
                    cost_per_kg_usd,
                };
                match client
                    .manufacturing(ManufacturingCommand::ApplyMaterialProfile {
                        tool_id: None,
                        layout_id: current_layout.clone(),
                        session_id: session.clone(),
                        base_revision,
                        selection,
                    })
                    .await?
                {
                    ManufacturingResponse::Status { .. } => {}
                    ManufacturingResponse::Error { error } => {
                        return Err(spiling_engine_client::ClientError::Manufacturing(error).into());
                    }
                    _ => return Err("unexpected project material application response".into()),
                }
            }
            Operation::StorageMaintenance(action, target) => {
                label = "storage_maintenance";
                let base_revision = info(client).await?.revision;
                let response = client
                    .project(ProjectCommand::StorageMaintenance {
                        session_id: session.clone(),
                        base_revision,
                        action,
                        target,
                    })
                    .await?;
                let ProjectResponse::OperationAccepted { operation } = response else {
                    return Err("storage maintenance requires a standard operation".into());
                };
                let result = geometry::wait_operation(client, &session, operation).await?;
                let JobResult::ProjectStorageMaintained {
                    action: completed,
                    stats,
                } = result
                else {
                    return Err("unexpected storage maintenance job result".into());
                };
                if completed != action {
                    return Err("storage maintenance action differs from request".into());
                }
                storage_maintenance = Some(serde_json::json!({ "action": action, "stats": stats }));
            }
            Operation::ApplyOptical(construction_index, bindings) => {
                label = "apply_optical";
                let captured = info(client).await?;
                let study = captured
                    .appearance_study
                    .optical
                    .as_ref()
                    .ok_or("application requires a retained optical study")?;
                let record = study
                    .report
                    .as_ref()
                    .ok_or("application requires an accepted optical report")?;
                let selection = study
                    .selection
                    .ok_or("application requires an explicitly accepted optical selection")?;
                let response = client
                    .project(ProjectCommand::ApplyOpticalConstruction {
                        session_id: session.clone(),
                        base_revision: captured.revision,
                        application: ApplyOpticalConstruction {
                            construction_index,
                            report_hash: record.hash.clone(),
                            selection,
                            bindings,
                        },
                    })
                    .await?;
                let ProjectResponse::OperationAccepted { operation } = response else {
                    return Err("optical application did not return its native operation".into());
                };
                match geometry::wait_operation(client,&session,operation).await? {
                    JobResult::OpticalConstructionApplied {info,construction_index:index}
                        if index==construction_index && info.revision.0==captured.revision.0+1 => {},
                    _=>return Err("optical application result does not bind the requested construction/revision".into()),
                }
            }
            Operation::OpticalStudy(request) => {
                label = "optical_study";
                let captured = info(client).await?;
                let response = client
                    .project(ProjectCommand::SetOpticalStudy {
                        session_id: session.clone(),
                        base_revision: captured.revision,
                        request,
                    })
                    .await?;
                complete(client, response).await?;
            }
            Operation::OpticalAccept(choice) => {
                label = "optical_accept";
                let captured = info(client).await?;
                let (revision, record, report) = optical_comparison
                    .as_ref()
                    .ok_or("optical accept requires an earlier complete comparison")?;
                let selection = choice
                    .map(|choice| match choice {
                        OpticalChoice::Requested => Ok(OpticalSelection::Requested),
                        OpticalChoice::Best => report
                            .alternatives
                            .first()
                            .copied()
                            .map(|index| OpticalSelection::Candidate { index })
                            .ok_or("optical search retained no assessed alternative"),
                        OpticalChoice::Candidate(index) => {
                            Ok(OpticalSelection::Candidate { index })
                        }
                    })
                    .transpose()?;
                if *revision != captured.revision
                    || !report.is_complete()
                    || selection
                        .as_ref()
                        .is_some_and(|selection| !report.has_selection(selection))
                {
                    return Err("optical acceptance does not match the latest complete current-revision comparison".into());
                }
                let response = client
                    .project(ProjectCommand::AcceptOpticalReport {
                        session_id: session.clone(),
                        base_revision: captured.revision,
                        report_hash: record.hash.clone(),
                        selection,
                    })
                    .await?;
                complete(client, response).await?;
            }
            Operation::OpticalCompare | Operation::OpticalReport => {
                let export = matches!(operation, Operation::OpticalReport);
                label = if export {
                    "optical_report"
                } else {
                    "optical_compare"
                };
                let captured = info(client).await?;
                let study = captured
                    .appearance_study
                    .optical
                    .as_ref()
                    .ok_or("optical comparison requires a study request")?;
                let palette = captured
                    .appearance_study
                    .palette
                    .as_ref()
                    .ok_or("optical comparison requires a palette")?;
                let command = if export {
                    ProjectCommand::GetOpticalReport {
                        session_id: session.clone(),
                        base_revision: captured.revision,
                    }
                } else {
                    ProjectCommand::CompareOptical {
                        session_id: session.clone(),
                        base_revision: captured.revision,
                    }
                };
                let ProjectResponse::OperationAccepted { operation } =
                    client.project(command).await?
                else {
                    return Err("optical comparison did not return an operation".into());
                };
                match geometry::wait_operation(client, &session, operation).await? {
                    JobResult::OpticalCompared {
                        project_id,
                        captured_revision,
                        record,
                        resource,
                    } => {
                        if project_id != captured.project_id
                            || captured_revision != captured.revision
                            || export && study.report.as_ref() != Some(&record)
                        {
                            return Err(
                                "optical report disagrees with captured project/study".into()
                            );
                        }
                        let report = client.fetch_optical_report(&record, &resource).await?;
                        report.matches_inputs(palette, study.request.as_ref())?;
                        if export {
                            optical_report_output
                                .as_deref_mut()
                                .ok_or("optical report output was not admitted")?
                                .write(&report.encode()?)?;
                        }
                        optical_evidence.push(serde_json::json!({
                            "operation": label, "project_id": project_id, "captured_revision": captured_revision,
                            "record": record, "resource": resource, "report": report,
                        }));
                        if !export {
                            optical_comparison = Some((captured_revision, record, report));
                        }
                    }
                    _ => return Err("unexpected optical comparison result".into()),
                }
            }
            Operation::AppearancePalette(source) => {
                label = "appearance_palette";
                let project_revision = info(client).await?.revision;
                let response = client
                    .project(ProjectCommand::ImportAppearancePalette {
                        session_id: session.clone(),
                        base_revision: project_revision,
                        source,
                    })
                    .await?;
                let ProjectResponse::OperationAccepted { operation } = response else {
                    return Err("palette import did not return an operation".into());
                };
                match geometry::wait_operation(client, &session, operation).await? {
                    JobResult::AppearancePaletteImported {
                        info: receipt,
                        palette,
                    } => {
                        palette.validate()?;
                        if info(client).await? != receipt {
                            return Err(
                                "palette receipt disagrees with authoritative project".into()
                            );
                        }
                    }
                    _ => return Err("unexpected palette import result".into()),
                }
            }
            Operation::AppearanceTarget(_) | Operation::AppearanceLimits(_) => {
                label = "appearance_target";
                let captured = info(client).await?;
                let (target, limits) = match operation {
                    Operation::AppearanceTarget(target) => {
                        (target, captured.appearance_study.limits)
                    }
                    Operation::AppearanceLimits(limits) => (
                        captured
                            .appearance_study
                            .target
                            .clone()
                            .ok_or("appearance limits require a target first")?,
                        limits,
                    ),
                    _ => unreachable!(),
                };
                let response = client
                    .project(ProjectCommand::SetAppearanceTarget {
                        session_id: session.clone(),
                        base_revision: captured.revision,
                        target,
                        limits,
                    })
                    .await?;
                complete(client, response).await?;
            }
            Operation::AppearanceAccept(selection) => {
                label = "appearance_accept";
                let captured = info(client).await?;
                let (revision, record, report) = appearance_comparison
                    .as_ref()
                    .ok_or("appearance accept requires an earlier complete comparison")?;
                if *revision != captured.revision
                    || !report.is_complete()
                    || selection
                        .as_ref()
                        .is_some_and(|key| !report.has_selection(key))
                {
                    return Err("appearance acceptance does not match the latest complete current-revision comparison".into());
                }
                let response = client
                    .project(ProjectCommand::AcceptAppearanceReport {
                        session_id: session.clone(),
                        base_revision: captured.revision,
                        report_hash: record.hash.clone(),
                        selection,
                    })
                    .await?;
                complete(client, response).await?;
            }
            Operation::AppearanceCompare | Operation::AppearanceReport => {
                let export = matches!(operation, Operation::AppearanceReport);
                label = if export {
                    "appearance_report"
                } else {
                    "appearance_compare"
                };
                let captured = info(client).await?;
                let command = if export {
                    ProjectCommand::GetAppearanceReport {
                        session_id: session.clone(),
                        base_revision: captured.revision,
                    }
                } else {
                    ProjectCommand::CompareAppearance {
                        session_id: session.clone(),
                        base_revision: captured.revision,
                    }
                };
                let ProjectResponse::OperationAccepted { operation } =
                    client.project(command).await?
                else {
                    return Err("appearance comparison did not return an operation".into());
                };
                match geometry::wait_operation(client, &session, operation).await? {
                    JobResult::AppearanceCompared {
                        project_id,
                        captured_revision,
                        record,
                        resource,
                    } => {
                        if project_id != captured.project_id
                            || captured_revision != captured.revision
                        {
                            return Err("appearance report disagrees with captured project".into());
                        }
                        let report = client.fetch_appearance_report(&record, &resource).await?;
                        if export {
                            appearance_report_output
                                .as_deref_mut()
                                .ok_or("appearance report output was not admitted")?
                                .write(&report.encode()?)?;
                        }
                        appearance_evidence.push(serde_json::json!({
                            "operation": label, "project_id": project_id, "captured_revision": captured_revision,
                            "record": record, "resource": resource, "report": report,
                        }));
                        if !export {
                            appearance_comparison = Some((captured_revision, record, report));
                        }
                    }
                    _ => return Err("unexpected appearance comparison result".into()),
                }
            }
            Operation::SurfaceImage(occurrence_id, face_id, scope, source, parameters) => {
                label = "surface_image";
                let summary = geometry::scene(client, &session).await?;
                let (_, occurrences) = geometry::records(client, &summary).await?;
                let occurrence = occurrences
                    .iter()
                    .find(|row| row.occurrence_id == occurrence_id)
                    .ok_or("surface target occurrence is not in the current project")?;
                let reference = FaceRef {
                    session_id: session.clone(),
                    scene_revision: summary.revision,
                    occurrence_id,
                    definition_id: occurrence.definition_id.clone(),
                    face_id,
                };
                match geometry::control(
                    client,
                    GeometryCommand::InspectFace {
                        reference: reference.clone(),
                    },
                )
                .await?
                {
                    GeometryResponse::FaceInspection { inspection }
                        if inspection.reference == reference => {}
                    _ => return Err("surface target native face inspection mismatch".into()),
                }
                let base_revision = info(client).await?.revision;
                let response = client
                    .project(ProjectCommand::ImportSurfaceImageFinish {
                        session_id: session.clone(),
                        base_revision,
                        reference,
                        scope,
                        source,
                        parameters,
                    })
                    .await?;
                match response {
                    ProjectResponse::OperationAccepted { operation } => {
                        match geometry::wait_operation(client, &session, operation).await? {
                            JobResult::SurfaceImageImported {
                                info: receipt,
                                image,
                                layer_id,
                            } => {
                                image.validate()?;
                                if info(client).await? != receipt {
                                    return Err("surface image receipt disagrees with authoritative project".into());
                                }
                                image_evidence = Some(serde_json::json!({
                                    "project": receipt, "image": image, "layer_id": layer_id,
                                }));
                            }
                            _ => return Err("unexpected surface image import result".into()),
                        }
                    }
                    _ => return Err("surface image import did not return an operation".into()),
                }
            }
            Operation::ExportSurfaceImage(image_hash) => {
                label = "surface_image_export";
                let captured = info(client).await?;
                let response = client
                    .project(ProjectCommand::GetSurfaceImage {
                        session_id: session.clone(),
                        base_revision: captured.revision,
                        image_hash: image_hash.clone(),
                    })
                    .await?;
                let ProjectResponse::OperationAccepted { operation } = response else {
                    return Err("surface image retrieval did not return an operation".into());
                };
                match geometry::wait_operation(client, &session, operation).await? {
                    JobResult::SurfaceImagePrepared {
                        project_id,
                        captured_revision,
                        record,
                        resource,
                    } => {
                        spiling_contracts::native::validate_surface_image_prepared_binding(
                            &project_id,
                            captured_revision,
                            &record,
                            &resource,
                        )
                        .map_err(spiling_engine_client::ClientError::Protocol)?;
                        if project_id != captured.project_id
                            || captured_revision != captured.revision
                            || record.image_hash != image_hash
                        {
                            return Err(
                                "surface image result disagrees with captured project".into()
                            );
                        }
                        let bytes = client.fetch_surface_image(&record, &resource).await?;
                        surface_image_output
                            .as_deref_mut()
                            .ok_or("surface image output was not admitted")?
                            .write(&bytes)?;
                        image_evidence = Some(serde_json::json!({
                            "project_id": project_id, "captured_revision": captured_revision,
                            "record": record, "resource": resource,
                        }));
                    }
                    _ => return Err("unexpected surface image retrieval result".into()),
                }
            }
            Operation::SurfaceFinish(occurrence_id, face_id, scope, finish) => {
                label = "surface_finish";
                let summary = geometry::scene(client, &session).await?;
                let (_, occurrences) = geometry::records(client, &summary).await?;
                let occurrence = occurrences
                    .iter()
                    .find(|row| row.occurrence_id == occurrence_id)
                    .ok_or("surface target occurrence is not in the current project")?;
                let face_ref = FaceRef {
                    session_id: session.clone(),
                    scene_revision: summary.revision,
                    occurrence_id,
                    definition_id: occurrence.definition_id.clone(),
                    face_id,
                };
                match geometry::control(
                    client,
                    GeometryCommand::InspectFace {
                        reference: face_ref.clone(),
                    },
                )
                .await?
                {
                    GeometryResponse::FaceInspection { inspection }
                        if inspection.reference == face_ref => {}
                    _ => return Err("surface target native face inspection mismatch".into()),
                }
                let base_revision = info(client).await?.revision;
                let response = client
                    .project(ProjectCommand::AddSurfaceFinish {
                        session_id: session.clone(),
                        base_revision,
                        face_ref,
                        scope,
                        finish,
                    })
                    .await?;
                complete(client, response).await?;
            }
            Operation::RemoveSurfaceFinish(layer_id) => {
                label = "remove_surface_finish";
                let base_revision = info(client).await?.revision;
                let response = client
                    .project(ProjectCommand::RemoveSurfaceFinish {
                        session_id: session.clone(),
                        base_revision,
                        layer_id,
                    })
                    .await?;
                complete(client, response).await?;
            }
            Operation::SurfaceFinishEnabled(layer_id, enabled) => {
                label = "surface_finish_enabled";
                let base_revision = info(client).await?.revision;
                let response = client
                    .project(ProjectCommand::SetSurfaceFinishEnabled {
                        session_id: session.clone(),
                        base_revision,
                        layer_id,
                        enabled,
                    })
                    .await?;
                complete(client, response).await?;
            }
            Operation::ProcessSet(..)
            | Operation::ProcessSetBox { .. }
            | Operation::ProcessReset(..)
            | Operation::ProcessEdit(_) => {
                let edit = match operation {
                    Operation::ProcessSet(occurrence_id, kind, value) => {
                        label = "process_set";
                        let ProcessValue::SparseFraction { fraction } = value;
                        ProcessEdit::SetSparseFraction {
                            scope: process_scope(client, occurrence_id, kind).await?,
                            fraction,
                        }
                    }
                    Operation::ProcessSetBox {
                        occurrence,
                        scope,
                        min,
                        max,
                        fraction,
                        interface,
                    } => {
                        label = "process_set_box";
                        ProcessEdit::SetBoxSparseFraction {
                            scope: process_scope(client, occurrence, scope).await?,
                            min,
                            max,
                            fraction,
                            interface,
                        }
                    }
                    Operation::ProcessReset(occurrence_id, kind) => {
                        label = "process_reset";
                        ProcessEdit::Reset {
                            scope: process_scope(client, occurrence_id, kind).await?,
                        }
                    }
                    Operation::ProcessEdit(edit) => {
                        label = "process_edit";
                        edit
                    }
                    _ => unreachable!(),
                };
                let base_revision = info(client).await?.revision;
                let response = client
                    .project(ProjectCommand::EditProcess {
                        session_id: session.clone(),
                        base_revision,
                        edit,
                    })
                    .await?;
                complete(client, response).await?;
            }
            Operation::ProcessResolve(occurrence_id) => {
                label = "process_resolve";
                let project = info(client).await?;
                let resolved = project
                    .resolved_process
                    .iter()
                    .find(|resolved| resolved.occurrence_id == occurrence_id)
                    .ok_or("process resolution requires an explicit manufacturing intent and a current occurrence")?;
                let evidence = serde_json::json!({
                    "project_revision": project.revision,
                    "base_whole_owned_resolution": resolved,
                    "finite_box_intent": project.process_document.layers.iter().filter(|layer| match &layer.scope {
                        SurfaceScope::Definition{definition_id}=>definition_id==&resolved.definition_id,
                        SurfaceScope::Occurrence{occurrence_id,expected_definition_id}=>*occurrence_id==resolved.occurrence_id && expected_definition_id==&resolved.definition_id,
                    }).filter(|layer|layer.operations.iter().any(|operation|matches!(operation.selector,ProcessSelector::SourceBoxMm{..}))).collect::<Vec<_>>(),
                    "spatial_output_authority": "Fresh compiled process_resolution/region/interface records and actual emitted replay; base resolution excludes finite boxes",
                });
                process_inspections.push(evidence.clone());
                process_resolution = Some(evidence);
            }
            Operation::Printer(query) => {
                label = "printer";
                let printer = defaults::resolve_printer(client, &query).await?;
                // Refuse before changing the project's printer, as the
                // workbench never offers one-step settings for these setups.
                if defaults_requested && !printer.capture.setup.offers_default_settings() {
                    return Err(format!(
                        "{query:?} cannot get default print settings (not a complete single-tool Marlin setup); use --intent"
                    )
                    .into());
                }
                let project = info(client).await?;
                hardware_selection = printer
                    .binding
                    .map(|b| defaults::binding(&project, &workflow.path, &printer.capture, b))
                    .transpose()?;
                defaults::set_printer(client, &current_layout, printer.capture).await?;
                history.push(serde_json::json!({"step":"printer","resolved":printer.report}));
            }
            Operation::Defaults(material, quality, supports, support_interface, priority) => {
                label = "defaults";
                // Unspecified supports follow the printer, as in the workbench.
                let supports = match supports {
                    Some(choice) => choice,
                    None => info(client)
                        .await?
                        .hardware
                        .as_ref()
                        .map_or(SupportChoice::Automatic, |h| {
                            SupportChoice::default_for(&h.setup.printer)
                        }),
                };
                history.push(
                    defaults::create(
                        client,
                        &current_layout,
                        &material,
                        quality,
                        supports,
                        support_interface.as_deref(),
                        priority,
                    )
                    .await?,
                );
            }
            Operation::ListPrinters => {
                label = "list_printers";
                history.push(defaults::list_printers(client).await?);
            }
            Operation::ListMaterials => {
                label = "list_materials";
                history.push(defaults::list_materials(client, true).await?);
            }
            Operation::Hardware(capture) => {
                label = "hardware";
                let base_revision = info(client).await?.revision;
                client
                    .project(ProjectCommand::SetHardware {
                        layout_id: current_layout.clone(),
                        session_id: session.clone(),
                        base_revision,
                        capture,
                    })
                    .await?;
            }
            Operation::LocalHardware(machine, plate, face) => {
                label = "hardware_local";
                let personal = client.rpc().library_hardware().await?;
                let capture = personal.hardware.capture(&machine, &plate, &face)?;
                let project = info(client).await?;
                let binding = spiling_contracts::hardware::LocalProjectHardwareBinding {
                    layout_id: project.layout_id.clone(),
                    project_id: project.project_id.as_str().into(),
                    attachment: workflow.path.clone(),
                    capture_hash: capture.hash()?,
                    machine_id: machine.clone(),
                    plate_id: plate,
                    machine_generation: personal
                        .hardware
                        .machines
                        .iter()
                        .find(|m| m.id == machine)
                        .expect("capture checked")
                        .generation,
                };
                let base_revision = project.revision;
                client
                    .project(ProjectCommand::SetHardware {
                        layout_id: current_layout.clone(),
                        session_id: session.clone(),
                        base_revision,
                        capture: Some(Arc::new(capture)),
                    })
                    .await?;
                hardware_selection = Some(binding);
            }
            Operation::InteriorPolicy(edit) => {
                label = "interior_policy";
                let base_revision = info(client).await?.revision;
                match client
                    .manufacturing(ManufacturingCommand::EditInteriorPolicy {
                        layout_id: current_layout.clone(),
                        session_id: session.clone(),
                        base_revision,
                        edit,
                    })
                    .await?
                {
                    ManufacturingResponse::Status { .. } => {}
                    ManufacturingResponse::Error { error } => {
                        return Err(spiling_engine_client::ClientError::Manufacturing(error).into());
                    }
                    _ => return Err("unexpected interior policy response".into()),
                }
            }
            Operation::Infill(policy, fraction) => {
                label = "infill";
                let (intent, base_revision) = match client
                    .manufacturing(ManufacturingCommand::Get {
                        session_id: session.clone(),
                        layout_id: current_layout.clone(),
                    })
                    .await?
                {
                    ManufacturingResponse::Status {
                        intent: Some(intent),
                        info,
                        ..
                    } => (intent, info.revision),
                    ManufacturingResponse::Status { intent: None, .. } => {
                        return Err(
                            "--infill and --infill-percent require --material or --intent first"
                                .into(),
                        );
                    }
                    ManufacturingResponse::Error { error } => {
                        return Err(spiling_engine_client::ClientError::Manufacturing(error).into());
                    }
                    _ => return Err("unexpected manufacturing status response".into()),
                };
                let mut intent = Arc::unwrap_or_clone(intent);
                if let Some(policy) = policy {
                    intent.recipe.sparse_infill = policy;
                }
                if let Some(fraction) = fraction {
                    intent.recipe.infill_fraction = fraction;
                }
                intent.validate()?;
                let summary = defaults::summary(&intent);
                match client
                    .manufacturing(ManufacturingCommand::SetIntent {
                        layout_id: current_layout.clone(),
                        session_id: session.clone(),
                        base_revision,
                        intent: Arc::new(intent),
                    })
                    .await?
                {
                    ManufacturingResponse::Status { .. } => {
                        history.push(serde_json::json!({"step":"infill", "selected":summary}))
                    }
                    ManufacturingResponse::Error { error } => {
                        return Err(spiling_engine_client::ClientError::Manufacturing(error).into());
                    }
                    _ => return Err("unexpected infill update response".into()),
                }
            }
            Operation::AddFaceRule(rule) => {
                label = "face_rule";
                let (intent, base_revision) = match client
                    .manufacturing(ManufacturingCommand::Get {
                        layout_id: current_layout.clone(),
                        session_id: session.clone(),
                    })
                    .await?
                {
                    ManufacturingResponse::Status {
                        intent: Some(intent),
                        info,
                        ..
                    } => (intent, info.revision),
                    ManufacturingResponse::Status { intent: None, .. } => {
                        return Err("--face-rule requires --material or --intent first".into());
                    }
                    ManufacturingResponse::Error { error } => {
                        return Err(spiling_engine_client::ClientError::Manufacturing(error).into());
                    }
                    _ => return Err("unexpected manufacturing status response".into()),
                };
                let mut intent = Arc::unwrap_or_clone(intent);
                let key = rule.kind.discriminant_key();
                intent.recipe.face_rules.retain(|existing| {
                    !(existing.occurrence_id == rule.occurrence_id
                        && existing.face_id == rule.face_id
                        && existing.kind.discriminant_key() == key)
                });
                intent.recipe.face_rules.push(rule.clone());
                intent.validate()?;
                match client
                    .manufacturing(ManufacturingCommand::SetIntent {
                        layout_id: current_layout.clone(),
                        session_id: session.clone(),
                        base_revision,
                        intent: Arc::new(intent),
                    })
                    .await?
                {
                    ManufacturingResponse::Status { .. } => {
                        history.push(serde_json::json!({ "step": "face_rule", "rule": rule }));
                    }
                    ManufacturingResponse::Error { error } => {
                        return Err(spiling_engine_client::ClientError::Manufacturing(error).into());
                    }
                    _ => return Err("unexpected face-rule update response".into()),
                }
            }
            Operation::RecipePhysics(patch) => {
                label = "recipe_physics";
                let (intent, base_revision) = match client
                    .manufacturing(ManufacturingCommand::Get {
                        layout_id: current_layout.clone(),
                        session_id: session.clone(),
                    })
                    .await?
                {
                    ManufacturingResponse::Status {
                        intent: Some(intent),
                        info,
                        ..
                    } => (intent, info.revision),
                    ManufacturingResponse::Status { intent: None, .. } => {
                        return Err(
                            "print physics flags require --material or --intent first".into()
                        );
                    }
                    ManufacturingResponse::Error { error } => {
                        return Err(spiling_engine_client::ClientError::Manufacturing(error).into());
                    }
                    _ => return Err("unexpected manufacturing status response".into()),
                };
                let mut intent = Arc::unwrap_or_clone(intent);
                if let Some(order) = patch.wall_order {
                    intent.recipe.wall_order = order;
                }
                if let Some(scarf) = patch.scarf_seam {
                    intent.recipe.scarf_seam = scarf;
                }
                if let Some(ironing) = patch.ironing {
                    intent.recipe.top_surface.ironing = ironing;
                }
                if let Some(monotonic) = patch.monotonic_top {
                    intent.recipe.top_surface.monotonic = monotonic;
                }
                if let Some(one_wall) = patch.one_wall_top {
                    intent.recipe.top_surface.one_wall_top = one_wall;
                }
                if let Some(sheen) = patch.uniform_outer_sheen {
                    intent.recipe.top_surface.uniform_outer_sheen = sheen;
                }
                if let Some(ef) = patch.elephant_foot_mm {
                    intent.recipe.compensation.elephant_foot_mm = ef;
                }
                if let Some(hc) = patch.hole_compensation_mm {
                    intent.recipe.compensation.hole_compensation_mm = hc;
                }
                if let Some(xy) = patch.xy_scale_factor {
                    intent.recipe.compensation.xy_scale_factor = xy;
                }
                if let Some(z) = patch.z_scale_factor {
                    intent.recipe.compensation.z_scale_factor = z;
                }
                if let Some(avoid) = patch.avoid_crossing_walls {
                    intent.recipe.process.avoid_crossing_walls = avoid;
                }
                if let Some(brim) = patch.brim {
                    intent.recipe.brim = brim;
                }
                if let Some(skirt) = patch.skirt {
                    intent.recipe.skirt = skirt;
                }
                intent.validate()?;
                match client
                    .manufacturing(ManufacturingCommand::SetIntent {
                        layout_id: current_layout.clone(),
                        session_id: session.clone(),
                        base_revision,
                        intent: Arc::new(intent),
                    })
                    .await?
                {
                    ManufacturingResponse::Status { .. } => {
                        history.push(serde_json::json!({ "step": "recipe_physics" }));
                    }
                    ManufacturingResponse::Error { error } => {
                        return Err(spiling_engine_client::ClientError::Manufacturing(error).into());
                    }
                    _ => return Err("unexpected recipe-physics update response".into()),
                }
            }
            Operation::ClearFaceRules(occ_filter) => {
                label = "clear_face_rules";
                let (intent, base_revision) = match client
                    .manufacturing(ManufacturingCommand::Get {
                        layout_id: current_layout.clone(),
                        session_id: session.clone(),
                    })
                    .await?
                {
                    ManufacturingResponse::Status {
                        intent: Some(intent),
                        info,
                        ..
                    } => (intent, info.revision),
                    ManufacturingResponse::Status { intent: None, .. } => {
                        return Err(
                            "--clear-face-rules requires --material or --intent first".into()
                        );
                    }
                    ManufacturingResponse::Error { error } => {
                        return Err(spiling_engine_client::ClientError::Manufacturing(error).into());
                    }
                    _ => return Err("unexpected manufacturing status response".into()),
                };
                let mut intent = Arc::unwrap_or_clone(intent);
                if let Some(occ) = occ_filter {
                    intent.recipe.face_rules.retain(|r| r.occurrence_id != occ);
                } else {
                    intent.recipe.face_rules.clear();
                }
                intent.validate()?;
                match client
                    .manufacturing(ManufacturingCommand::SetIntent {
                        layout_id: current_layout.clone(),
                        session_id: session.clone(),
                        base_revision,
                        intent: Arc::new(intent),
                    })
                    .await?
                {
                    ManufacturingResponse::Status { .. } => {
                        history.push(serde_json::json!({
                            "step": "clear_face_rules",
                            "occurrence_id": occ_filter.map(|o| o.get()),
                        }));
                    }
                    ManufacturingResponse::Error { error } => {
                        return Err(spiling_engine_client::ClientError::Manufacturing(error).into());
                    }
                    _ => return Err("unexpected clear-face-rules response".into()),
                }
            }
            Operation::AddLayerPause(pause) => {
                label = "add_layer_pause";
                let (intent, base_revision) = match client
                    .manufacturing(ManufacturingCommand::Get {
                        layout_id: current_layout.clone(),
                        session_id: session.clone(),
                    })
                    .await?
                {
                    ManufacturingResponse::Status {
                        intent: Some(intent),
                        info,
                        ..
                    } => (intent, info.revision),
                    ManufacturingResponse::Status { intent: None, .. } => {
                        return Err(
                            "--pause-at-layer / --filament-change-at-layer requires --material or --intent first"
                                .into(),
                        );
                    }
                    ManufacturingResponse::Error { error } => {
                        return Err(spiling_engine_client::ClientError::Manufacturing(error).into());
                    }
                    _ => return Err("unexpected manufacturing status response".into()),
                };
                let mut intent = Arc::unwrap_or_clone(intent);
                let layer_index = pause.layer_index;
                intent
                    .recipe
                    .layer_pauses
                    .retain(|lp| lp.layer_index != layer_index);
                intent.recipe.layer_pauses.push(pause);
                intent.recipe.layer_pauses.sort_by_key(|lp| lp.layer_index);
                intent.validate()?;
                match client
                    .manufacturing(ManufacturingCommand::SetIntent {
                        layout_id: current_layout.clone(),
                        session_id: session.clone(),
                        base_revision,
                        intent: Arc::new(intent),
                    })
                    .await?
                {
                    ManufacturingResponse::Status { .. } => {
                        history.push(serde_json::json!({
                            "step": "add_layer_pause",
                            "layer_index": layer_index,
                        }));
                    }
                    ManufacturingResponse::Error { error } => {
                        return Err(spiling_engine_client::ClientError::Manufacturing(error).into());
                    }
                    _ => return Err("unexpected add-layer-pause response".into()),
                }
            }
            Operation::ClearLayerPauses => {
                label = "clear_layer_pauses";
                let (intent, base_revision) = match client
                    .manufacturing(ManufacturingCommand::Get {
                        layout_id: current_layout.clone(),
                        session_id: session.clone(),
                    })
                    .await?
                {
                    ManufacturingResponse::Status {
                        intent: Some(intent),
                        info,
                        ..
                    } => (intent, info.revision),
                    ManufacturingResponse::Status { intent: None, .. } => {
                        return Err(
                            "--clear-layer-pauses requires --material or --intent first".into()
                        );
                    }
                    ManufacturingResponse::Error { error } => {
                        return Err(spiling_engine_client::ClientError::Manufacturing(error).into());
                    }
                    _ => return Err("unexpected manufacturing status response".into()),
                };
                let mut intent = Arc::unwrap_or_clone(intent);
                intent.recipe.layer_pauses.clear();
                intent.validate()?;
                match client
                    .manufacturing(ManufacturingCommand::SetIntent {
                        layout_id: current_layout.clone(),
                        session_id: session.clone(),
                        base_revision,
                        intent: Arc::new(intent),
                    })
                    .await?
                {
                    ManufacturingResponse::Status { .. } => {
                        history.push(serde_json::json!({ "step": "clear_layer_pauses" }));
                    }
                    ManufacturingResponse::Error { error } => {
                        return Err(spiling_engine_client::ClientError::Manufacturing(error).into());
                    }
                    _ => return Err("unexpected clear-layer-pauses response".into()),
                }
            }
            Operation::SetCustomStartGcode(raw) => {
                label = "custom_start_gcode";
                let (intent, base_revision) = match client
                    .manufacturing(ManufacturingCommand::Get {
                        layout_id: current_layout.clone(),
                        session_id: session.clone(),
                    })
                    .await?
                {
                    ManufacturingResponse::Status {
                        intent: Some(intent),
                        info,
                        ..
                    } => (intent, info.revision),
                    ManufacturingResponse::Status { intent: None, .. } => {
                        return Err("--start-gcode requires --material or --intent first".into());
                    }
                    ManufacturingResponse::Error { error } => {
                        return Err(spiling_engine_client::ClientError::Manufacturing(error).into());
                    }
                    _ => return Err("unexpected manufacturing status response".into()),
                };
                let mut intent = Arc::unwrap_or_clone(intent);
                let dialect = intent.printer.capabilities.output_dialect;
                let JobWorkflow::CompleteMarlin { job } = &mut intent.printer.workflow else {
                    return Err("--start-gcode requires a single-extruder complete workflow".into());
                };
                job.lifecycle.set_custom_start_gcode(&raw, dialect)?;
                intent.validate()?;
                match client
                    .manufacturing(ManufacturingCommand::SetIntent {
                        layout_id: current_layout.clone(),
                        session_id: session.clone(),
                        base_revision,
                        intent: Arc::new(intent),
                    })
                    .await?
                {
                    ManufacturingResponse::Status { .. } => {
                        history.push(serde_json::json!({ "step": "custom_start_gcode" }));
                    }
                    ManufacturingResponse::Error { error } => {
                        return Err(spiling_engine_client::ClientError::Manufacturing(error).into());
                    }
                    _ => return Err("unexpected custom-start-gcode response".into()),
                }
            }
            Operation::SetCustomEndGcode(raw) => {
                label = "custom_end_gcode";
                let (intent, base_revision) = match client
                    .manufacturing(ManufacturingCommand::Get {
                        layout_id: current_layout.clone(),
                        session_id: session.clone(),
                    })
                    .await?
                {
                    ManufacturingResponse::Status {
                        intent: Some(intent),
                        info,
                        ..
                    } => (intent, info.revision),
                    ManufacturingResponse::Status { intent: None, .. } => {
                        return Err("--end-gcode requires --material or --intent first".into());
                    }
                    ManufacturingResponse::Error { error } => {
                        return Err(spiling_engine_client::ClientError::Manufacturing(error).into());
                    }
                    _ => return Err("unexpected manufacturing status response".into()),
                };
                let mut intent = Arc::unwrap_or_clone(intent);
                let dialect = intent.printer.capabilities.output_dialect;
                let JobWorkflow::CompleteMarlin { job } = &mut intent.printer.workflow else {
                    return Err("--end-gcode requires a single-extruder complete workflow".into());
                };
                job.lifecycle.set_custom_end_gcode(&raw, dialect)?;
                intent.validate()?;
                match client
                    .manufacturing(ManufacturingCommand::SetIntent {
                        layout_id: current_layout.clone(),
                        session_id: session.clone(),
                        base_revision,
                        intent: Arc::new(intent),
                    })
                    .await?
                {
                    ManufacturingResponse::Status { .. } => {
                        history.push(serde_json::json!({ "step": "custom_end_gcode" }));
                    }
                    ManufacturingResponse::Error { error } => {
                        return Err(spiling_engine_client::ClientError::Manufacturing(error).into());
                    }
                    _ => return Err("unexpected custom-end-gcode response".into()),
                }
            }
            Operation::ClearCustomGcode => {
                label = "clear_custom_gcode";
                let (intent, base_revision) = match client
                    .manufacturing(ManufacturingCommand::Get {
                        layout_id: current_layout.clone(),
                        session_id: session.clone(),
                    })
                    .await?
                {
                    ManufacturingResponse::Status {
                        intent: Some(intent),
                        info,
                        ..
                    } => (intent, info.revision),
                    ManufacturingResponse::Status { intent: None, .. } => {
                        return Err(
                            "--clear-custom-gcode requires --material or --intent first".into()
                        );
                    }
                    ManufacturingResponse::Error { error } => {
                        return Err(spiling_engine_client::ClientError::Manufacturing(error).into());
                    }
                    _ => return Err("unexpected manufacturing status response".into()),
                };
                let mut intent = Arc::unwrap_or_clone(intent);
                let dialect = intent.printer.capabilities.output_dialect;
                let JobWorkflow::CompleteMarlin { job } = &mut intent.printer.workflow else {
                    return Err(
                        "--clear-custom-gcode requires a single-extruder complete workflow".into(),
                    );
                };
                job.lifecycle.set_custom_start_gcode("", dialect)?;
                job.lifecycle.set_custom_end_gcode("", dialect)?;
                intent.validate()?;
                match client
                    .manufacturing(ManufacturingCommand::SetIntent {
                        layout_id: current_layout.clone(),
                        session_id: session.clone(),
                        base_revision,
                        intent: Arc::new(intent),
                    })
                    .await?
                {
                    ManufacturingResponse::Status { .. } => {
                        history.push(serde_json::json!({ "step": "clear_custom_gcode" }));
                    }
                    ManufacturingResponse::Error { error } => {
                        return Err(spiling_engine_client::ClientError::Manufacturing(error).into());
                    }
                    _ => return Err("unexpected clear-custom-gcode response".into()),
                }
            }
            Operation::SetFilamentCostPerKg(cost) => {
                label = "filament_cost_per_kg";
                let (intent, base_revision) = match client
                    .manufacturing(ManufacturingCommand::Get {
                        layout_id: current_layout.clone(),
                        session_id: session.clone(),
                    })
                    .await?
                {
                    ManufacturingResponse::Status {
                        intent: Some(intent),
                        info,
                        ..
                    } => (intent, info.revision),
                    ManufacturingResponse::Status { intent: None, .. } => {
                        return Err(
                            "--filament-cost-per-kg requires --material or --intent first".into(),
                        );
                    }
                    ManufacturingResponse::Error { error } => {
                        return Err(spiling_engine_client::ClientError::Manufacturing(error).into());
                    }
                    _ => return Err("unexpected manufacturing status response".into()),
                };
                let mut intent = Arc::unwrap_or_clone(intent);
                let Some(profile) = intent.material_profile.as_mut() else {
                    return Err("--filament-cost-per-kg requires an active material profile".into());
                };
                profile.selection.cost_per_kg_usd = cost;
                if let JobWorkflow::CompleteMarlin { job } = &mut intent.printer.workflow
                    && let Some(DeliveryPackage::BambuGcode3mf { ams: Some(ams), .. }) =
                        &mut job.delivery
                    && let Some(slot0) = ams.slots.first_mut()
                {
                    slot0.cost_per_kg_usd = cost;
                }
                intent.validate()?;
                match client
                    .manufacturing(ManufacturingCommand::SetIntent {
                        layout_id: current_layout.clone(),
                        session_id: session.clone(),
                        base_revision,
                        intent: Arc::new(intent),
                    })
                    .await?
                {
                    ManufacturingResponse::Status { .. } => {
                        history.push(serde_json::json!({
                            "step": "filament_cost_per_kg",
                            "cost_per_kg_usd": cost,
                        }));
                    }
                    ManufacturingResponse::Error { error } => {
                        return Err(spiling_engine_client::ClientError::Manufacturing(error).into());
                    }
                    _ => return Err("unexpected filament-cost-per-kg response".into()),
                }
            }
            Operation::AmsOccurrenceSlot(occ, slot) => {
                label = "ams_slot";
                let (intent, base_revision) = match client
                    .manufacturing(ManufacturingCommand::Get {
                        layout_id: current_layout.clone(),
                        session_id: session.clone(),
                    })
                    .await?
                {
                    ManufacturingResponse::Status {
                        intent: Some(intent),
                        info,
                        ..
                    } => (intent, info.revision),
                    ManufacturingResponse::Status { intent: None, .. } => {
                        return Err("--ams-slot requires --material or --intent first".into());
                    }
                    ManufacturingResponse::Error { error } => {
                        return Err(spiling_engine_client::ClientError::Manufacturing(error).into());
                    }
                    _ => return Err("unexpected manufacturing status response".into()),
                };
                let updated = intent.set_bambu_ams_occurrence_slot(occ, slot, &[])?;
                match client
                    .manufacturing(ManufacturingCommand::SetIntent {
                        layout_id: current_layout.clone(),
                        session_id: session.clone(),
                        base_revision,
                        intent: Arc::new(updated),
                    })
                    .await?
                {
                    ManufacturingResponse::Status { .. } => {
                        history.push(serde_json::json!({
                            "step": "ams_slot",
                            "occurrence_id": occ.get(),
                            "slot": slot,
                        }));
                    }
                    ManufacturingResponse::Error { error } => {
                        return Err(spiling_engine_client::ClientError::Manufacturing(error).into());
                    }
                    _ => return Err("unexpected ams-slot update response".into()),
                }
            }
            Operation::SupportTuning {
                build_plate_only,
                overhang_threshold_deg,
            } => {
                label = "support_tuning";
                let (intent, base_revision) = match client
                    .manufacturing(ManufacturingCommand::Get {
                        layout_id: current_layout.clone(),
                        session_id: session.clone(),
                    })
                    .await?
                {
                    ManufacturingResponse::Status {
                        intent: Some(intent),
                        info,
                        ..
                    } => (intent, info.revision),
                    ManufacturingResponse::Status { intent: None, .. } => {
                        return Err(
                            "support tuning flags require --material or --intent first".into()
                        );
                    }
                    ManufacturingResponse::Error { error } => {
                        return Err(spiling_engine_client::ClientError::Manufacturing(error).into());
                    }
                    _ => return Err("unexpected manufacturing status response".into()),
                };
                let mut intent = Arc::unwrap_or_clone(intent);
                if matches!(intent.recipe.supports, SupportPolicy::Disabled) {
                    intent.recipe.supports = intent.automatic_support_policy()?;
                }
                if let SupportPolicy::Breakaway {
                    build_plate_only: bpo,
                    overhang_threshold_deg: angle,
                    ..
                } = &mut intent.recipe.supports
                {
                    if let Some(v) = build_plate_only {
                        *bpo = v;
                    }
                    if let Some(deg) = overhang_threshold_deg {
                        *angle = deg;
                    }
                }
                intent.validate()?;
                match client
                    .manufacturing(ManufacturingCommand::SetIntent {
                        layout_id: current_layout.clone(),
                        session_id: session.clone(),
                        base_revision,
                        intent: Arc::new(intent),
                    })
                    .await?
                {
                    ManufacturingResponse::Status { .. } => {
                        history.push(serde_json::json!({
                            "step": "support_tuning",
                            "build_plate_only": build_plate_only,
                            "overhang_threshold_deg": overhang_threshold_deg,
                        }));
                    }
                    ManufacturingResponse::Error { error } => {
                        return Err(spiling_engine_client::ClientError::Manufacturing(error).into());
                    }
                    _ => return Err("unexpected support-tuning update response".into()),
                }
            }
            Operation::Intent(intent) => {
                label = "intent";
                let base_revision = info(client).await?.revision;
                match client
                    .manufacturing(ManufacturingCommand::SetIntent {
                        layout_id: current_layout.clone(),
                        session_id: session.clone(),
                        base_revision,
                        intent,
                    })
                    .await?
                {
                    ManufacturingResponse::Status { .. } => {}
                    ManufacturingResponse::Error { error } => {
                        return Err(spiling_engine_client::ClientError::Manufacturing(error).into());
                    }
                    _ => return Err("unexpected set manufacturing intent response".into()),
                }
            }
            operation @ (Operation::MaterialReview(_)
            | Operation::MaterialSearch(_)
            | Operation::MaterialPage(_)) => {
                label = "material_review";
                let request = match operation {
                    Operation::MaterialReview(request) => *request,
                    Operation::MaterialSearch(query) => {
                        let mut request =
                            material_request.clone().unwrap_or(MaterialReviewRequest {
                                catalog: None,
                                query: String::new(),
                                offset: 0,
                            });
                        request.query = query;
                        request.offset = 0;
                        request
                    }
                    Operation::MaterialPage(offset) => {
                        let mut request = material_request
                            .clone()
                            .ok_or("review materials before requesting another page")?;
                        request.offset = offset;
                        request
                    }
                    _ => unreachable!(),
                };
                let base_revision = info(client).await?.revision;
                match client
                    .manufacturing(ManufacturingCommand::ReviewMaterials {
                        layout_id: current_layout.clone(),
                        session_id: session.clone(),
                        base_revision,
                        request: request.clone(),
                    })
                    .await?
                {
                    ManufacturingResponse::MaterialReview { report } => {
                        material_review = Some(report);
                        material_request = Some(request);
                    }
                    _ => return Err("unexpected material review response".into()),
                }
            }
            Operation::MaterialSelect(id, revision) => {
                label = "material_select";
                let review = material_review
                    .as_ref()
                    .ok_or("review a material catalog before selecting a profile")?;
                let candidate = review.candidates.iter().find(|c| c.selection.profile.id == id && c.selection.profile.revision == revision)
                    .ok_or("profile ID/revision is not in the reviewed page; search or change page first")?;
                if !candidate.issues.is_empty() {
                    return Err(format!(
                        "selected material is incompatible: {}",
                        candidate
                            .issues
                            .iter()
                            .map(|i| i.message.as_str())
                            .collect::<Vec<_>>()
                            .join("; ")
                    )
                    .into());
                }
                match client
                    .manufacturing(ManufacturingCommand::ApplyMaterialProfile {
                        tool_id: None,
                        layout_id: current_layout.clone(),
                        session_id: session.clone(),
                        base_revision: review.input_revision,
                        selection: candidate.selection.clone(),
                    })
                    .await?
                {
                    ManufacturingResponse::Status { .. } => {}
                    _ => return Err("unexpected material selection response".into()),
                }
            }
            Operation::MaterialProfile(tool_id, selection) => {
                label = "material_profile";
                let base_revision = info(client).await?.revision;
                match client
                    .manufacturing(ManufacturingCommand::ApplyMaterialProfile {
                        tool_id,
                        layout_id: current_layout.clone(),
                        session_id: session.clone(),
                        base_revision,
                        selection: *selection,
                    })
                    .await?
                {
                    ManufacturingResponse::Status { .. } => {}
                    ManufacturingResponse::Error { error } => {
                        return Err(spiling_engine_client::ClientError::Manufacturing(error).into());
                    }
                    _ => return Err("unexpected material profile response".into()),
                }
            }
            Operation::Preflight => {
                label = "preflight";
                preflight_report = Some(preflight(client).await?);
            }
            Operation::Compile => {
                label = "compile";
                let base_revision = info(client).await?.revision;
                match client
                    .manufacturing(ManufacturingCommand::Compile {
                        layout_id: current_layout.clone(),
                        session_id: session.clone(),
                        base_revision,
                    })
                    .await?
                {
                    ManufacturingResponse::OperationAccepted { operation } => {
                        if !matches!(
                            geometry::wait_operation(client, &session, operation).await?,
                            JobResult::ManufacturingCompiled { .. }
                        ) {
                            return Err("unexpected manufacturing compile job result".into());
                        }
                    }
                    ManufacturingResponse::Error { error } => {
                        return Err(spiling_engine_client::ClientError::Manufacturing(error).into());
                    }
                    _ => return Err("unexpected manufacturing compile response".into()),
                }
            }
            Operation::SendToPrinter {
                target,
                filename,
                timeout_seconds,
            } => {
                label = "send_to_printer";
                let project_revision = info(client).await?.revision;
                let receipt = client
                    .send_to_printer(spiling_contracts::native::SendToPrinterCommand {
                        session_id: session.clone(),
                        layout_id: current_layout.clone(),
                        base_revision: project_revision,
                        filename,
                        timeout_seconds,
                        target,
                    })
                    .await?;
                history.push(serde_json::json!({
                    "step": "send_to_printer",
                    "receipt": receipt,
                }));
            }
            Operation::Verify
            | Operation::ExportManufacturing
            | Operation::VerifyAndExportManufacturing => {
                let export = !matches!(operation, Operation::Verify);
                label = if export {
                    "manufacturing_export"
                } else {
                    "verify"
                };
                // Export also asks for the printer's delivery package; only
                // printers whose firmware takes one (Bambu) receive it.
                let output = if export {
                    VerificationOutput::ReportAndDeliveryPackage
                } else {
                    VerificationOutput::ReportOnly
                };
                let inspection = Box::pin(verify(client, output)).await?;
                let FreshInspection {
                    record,
                    report,
                    resource,
                    provenance,
                    replay_display,
                    delivery_package,
                } = inspection;
                if !report.verified {
                    return Err("manufacturing replay did not verify the emitted program".into());
                }
                if matches!(operation, Operation::VerifyAndExportManufacturing) {
                    let verified_at = std::time::Instant::now();
                    grouped_verify_elapsed = Some((verified_at - operation_started).as_micros());
                    operation_started = verified_at;
                }
                if export {
                    let bundle = client
                        .fetch_manufacturing_bundle(&record, &resource)
                        .await?;
                    let program = client.fetch_manufacturing_program(&record).await?;
                    let output = manufacturing_output
                        .as_deref_mut()
                        .ok_or("manufacturing export directory was not admitted")?;
                    output.write_manufacturing_bundle(&bundle, &program, &report, &provenance)?;
                    let package = match &delivery_package {
                        Some(descriptor) => {
                            let bytes = client.fetch_delivery_package(&record, descriptor).await?;
                            let name =
                                output.write_delivery_package(&bundle, descriptor, &bytes)?;
                            Some(serde_json::json!({ "file": name, "descriptor": descriptor }))
                        }
                        None => None,
                    };
                    export_evidence = Some(serde_json::json!({
                        "artifact": record, "verification": report,
                        "delivery_package": package,
                        "software_only": true, "not_machine_ready": true
                    }));
                }
                verification = Some(FreshInspection {
                    record,
                    report,
                    resource,
                    provenance,
                    replay_display,
                    delivery_package,
                });
            }
            Operation::ExportReplay => {
                label = "replay_export";
                let inspection =
                    Box::pin(verify(client, VerificationOutput::ReportAndMotion)).await?;
                if !inspection.report.verified {
                    return Err("manufacturing replay did not verify the emitted program".into());
                }
                let descriptor = inspection
                    .replay_display
                    .as_ref()
                    .ok_or("verified, but the replay display was omitted: actual motion exceeds the display budget; --manufacturing-out still exports the verified program")?;
                let bytes = client
                    .fetch_replay_document(&inspection.record, descriptor)
                    .await?;
                let output = replay_output
                    .as_deref_mut()
                    .ok_or("replay output file was not admitted")?;
                let mut reader = bytes.reader();
                let mut block = [0; 64 * 1024];
                loop {
                    let read = reader.read(&mut block)?;
                    if read == 0 {
                        break;
                    }
                    output.write(&block[..read])?;
                }
                replay_evidence = Some(serde_json::json!({
                    "artifact": inspection.record,
                    "verification": inspection.report,
                    "provenance": inspection.provenance,
                    "replay_display": descriptor,
                    "software_only": true, "not_machine_ready": true
                }));
                verification = Some(inspection);
            }
            Operation::Import(source, options) => {
                label = "import";
                let response = geometry::control(
                    client,
                    GeometryCommand::ImportPart {
                        display: display_demand,
                        session_id: session.clone(),
                        base_revision,
                        source,
                        options,
                        initial_pose: RigidPoseMm::IDENTITY,
                    },
                )
                .await?;
                let GeometryResponse::OperationAccepted { operation } = response else {
                    return Err("unexpected import response".into());
                };
                if !matches!(
                    geometry::wait_operation(client, &session, operation).await?,
                    JobResult::Scene { .. }
                ) {
                    return Err("unexpected import result".into());
                }
            }
            Operation::ReloadDefinition {
                definition_id,
                source,
                options,
                preview_only,
                confirm_ambiguous,
            } => {
                label = if preview_only {
                    "reload_preview"
                } else {
                    "reload"
                };
                let summary = geometry::scene(client, &session).await?;
                let target_def = match definition_id {
                    Some(id) => id,
                    None => {
                        let (defs, _) = geometry::records(client, &summary).await?;
                        if defs.len() != 1 {
                            return Err(format!(
                                "--reload without <definition_id>= requires a single definition in the scene (found {})",
                                defs.len()
                            )
                            .into());
                        }
                        defs[0].definition_id.clone()
                    }
                };
                let project_revision = info(client).await?.revision;
                let (_, diff, applied) = client
                    .reload_definition(
                        &summary,
                        project_revision,
                        target_def,
                        source,
                        options,
                        display_demand,
                        preview_only,
                        confirm_ambiguous,
                    )
                    .await?;
                history.push(serde_json::json!({
                    "step": label,
                    "applied": applied,
                    "old_definition_id": diff.old_definition_id,
                    "new_definition_id": diff.new_definition_id,
                    "preserved": diff.preserved_count,
                    "needs_confirm": diff.needs_confirm_count,
                    "removed": diff.removed_count,
                    "correspondences": diff.correspondences,
                }));
            }
            Operation::Add(definition_id, pose) => {
                label = "add";
                let response = geometry::control(
                    client,
                    GeometryCommand::AddInstance {
                        session_id: session.clone(),
                        base_revision,
                        definition_id,
                        pose,
                    },
                )
                .await?;
                if !matches!(response, GeometryResponse::SceneChanged { .. }) {
                    return Err("unexpected add response".into());
                }
            }
            Operation::Pose(occurrence_id, pose) => {
                label = "pose";
                let project_revision = info(client).await?.revision;
                let response = geometry::control(
                    client,
                    GeometryCommand::SetInstancePose {
                        session_id: session.clone(),
                        base_revision,
                        project_revision,
                        occurrence_id,
                        pose,
                    },
                )
                .await?;
                if !matches!(response, GeometryResponse::SceneChanged { .. }) {
                    return Err("unexpected pose response".into());
                }
            }
            Operation::Plate(action) => {
                label = "plate";
                Box::pin(plates::execute(client, action)).await?;
                layout_proposal = None;
                alternative_evaluation = None;
            }
            Operation::PrepareLayout(request) => {
                label = "prepare_layout";
                let proposal = Box::pin(layout::prepare(client, request)).await?;
                layout_evidence.push(proposal.clone());
                layout_proposal = Some(proposal);
            }
            Operation::ApplyLayout => {
                label = "apply_layout";
                let p = layout_proposal
                    .as_ref()
                    .ok_or("prepare a layout before applying")?;
                Box::pin(layout::apply(client, p)).await?;
                layout_proposal = None;
            }
            Operation::PlaceOnBed(occurrence_id, center, auto_orient) => {
                label = match (occurrence_id, center, auto_orient) {
                    (Some(_), _, true) => "auto_orient",
                    (None, _, true) => "auto_orient_all",
                    (Some(_), false, false) => "place_on_bed",
                    (Some(_), true, false) => "center_on_bed",
                    (None, false, false) => "place_all_on_bed",
                    (None, true, false) => "center_all_on_bed",
                };
                // One engine rule for both clients: optionally pick a better
                // resting orientation, rest the part (or the plate as a group),
                // keep XY when admitted there, else centre on the usable region.
                let summary = geometry::scene(client, &session).await?;
                let project_revision = info(client).await?.revision;
                let (_, placement) = client
                    .place_on_bed_oriented(
                        &summary,
                        project_revision,
                        occurrence_id,
                        center,
                        auto_orient,
                    )
                    .await?;
                if placement.outcome == BedGroupOutcome::DoesNotFit {
                    return Err(BuildEnvelopeExceeded {
                        placed_bounds_mm: placement.placed_bounds_mm,
                        build_envelope: placement.build_envelope_mm,
                    }
                    .into());
                }
            }
            Operation::LayFlatFace(occurrence_id, face_id) => {
                label = "lay_flat_face";
                let summary = geometry::scene(client, &session).await?;
                let project_revision = info(client).await?.revision;
                let (_, placement) = client
                    .lay_flat_face_on_bed(
                        &summary,
                        project_revision,
                        occurrence_id,
                        face_id.clone(),
                        false,
                    )
                    .await?;
                if placement.outcome == BedGroupOutcome::DoesNotFit {
                    return Err(BuildEnvelopeExceeded {
                        placed_bounds_mm: placement.placed_bounds_mm,
                        build_envelope: placement.build_envelope_mm,
                    }
                    .into());
                }
                history.push(serde_json::json!({
                    "step": "lay_flat_face",
                    "occurrence_id": occurrence_id,
                    "face_id": face_id,
                    "outcome": placement.outcome,
                }));
            }
            Operation::OrientGoal(occurrence_id, goal, axis) => {
                label = "orient_goal";
                let summary = geometry::scene(client, &session).await?;
                let project_revision = info(client).await?.revision;
                let (_, placement) = client
                    .place_on_bed_with_goal(
                        &summary,
                        project_revision,
                        Some(occurrence_id),
                        false,
                        true,
                        Some(goal),
                        axis,
                    )
                    .await?;
                if placement.outcome == BedGroupOutcome::DoesNotFit {
                    return Err(BuildEnvelopeExceeded {
                        placed_bounds_mm: placement.placed_bounds_mm,
                        build_envelope: placement.build_envelope_mm,
                    }
                    .into());
                }
                history.push(serde_json::json!({
                    "step": "orient_goal",
                    "occurrence_id": occurrence_id,
                    "goal": goal,
                    "outcome": placement.outcome,
                }));
            }
            Operation::ProposeOrientations(occurrence_id, axis) => {
                label = "propose_orientations";
                let summary = geometry::scene(client, &session).await?;
                let project_revision = info(client).await?.revision;
                let (returned_id, proposals) = client
                    .propose_orientations(&summary, project_revision, occurrence_id, axis)
                    .await?;
                history.push(serde_json::json!({
                    "step": "propose_orientations",
                    "occurrence_id": returned_id,
                    "proposals": proposals,
                }));
            }
            Operation::Remove(occurrence_id) => {
                label = "remove";
                let response = geometry::control(
                    client,
                    GeometryCommand::RemoveInstance {
                        session_id: session.clone(),
                        base_revision,
                        occurrence_id,
                    },
                )
                .await?;
                if !matches!(response, GeometryResponse::SceneChanged { .. }) {
                    return Err("unexpected remove response".into());
                }
            }
            Operation::Undo | Operation::Redo => {
                let command = if matches!(operation, Operation::Undo) {
                    label = "undo";
                    ProjectCommand::Undo {
                        session_id: session.clone(),
                        base_revision,
                    }
                } else {
                    label = "redo";
                    ProjectCommand::Redo {
                        session_id: session.clone(),
                        base_revision,
                    }
                };
                let response = client.project(command).await?;
                complete(client, response).await?;
            }
            Operation::Save(target) => {
                label = "save";
                let saved_attachment = target.clone().or_else(|| attachment.clone());
                let result: Result<(), Error> = async {
                    let response = client
                        .project(ProjectCommand::Save {
                            session_id: session.clone(),
                            base_revision,
                            target,
                            copy_only: false,
                        })
                        .await?;
                    complete(client, response).await
                }
                .await;
                if let Err(error) = result {
                    if error
                        .downcast_ref::<spiling_engine_client::ClientError>()
                        .is_some_and(|error| !error.is_fatal())
                    {
                        let project = info(client).await?;
                        return Err(Box::new(SaveFailure { error, project }));
                    }
                    return Err(error);
                }
                attachment = saved_attachment;
                if let (Some(binding), Some(path)) = (&hardware_selection, &attachment) {
                    let project = info(client).await?;
                    if project.layout_id == binding.layout_id
                        && project
                            .hardware
                            .as_ref()
                            .and_then(|c| c.hash().ok())
                            .as_ref()
                            == Some(&binding.capture_hash)
                    {
                        let result: Result<LibraryWriteReceipt, Error> = async {
                            let mut personal = client.rpc().library_hardware().await?;
                            let mut binding = binding.clone();
                            binding.attachment = path.clone();
                            personal.hardware.bindings.retain(|b| {
                                b.project_id != binding.project_id
                                    || b.layout_id != binding.layout_id
                                    || b.attachment != binding.attachment
                            });
                            personal.hardware.bindings.push(binding);
                            let request = LibraryWrite {
                                library_id: personal.identity.as_ref().map(|i| i.id.clone()),
                                base_revision: personal.identity.map_or(0, |i| i.revision),
                                request_id: uuid::Uuid::new_v4().to_string(),
                                mutation: LibraryMutation::ReplaceHardware {
                                    hardware: personal.hardware,
                                },
                            };
                            Ok(client.rpc().library_write(&request).await?)
                        }
                        .await;
                        hardware_association = Some(match result {
                            Ok(receipt) => {
                                serde_json::json!({"project_saved": true, "private_association": receipt})
                            }
                            Err(error) => {
                                serde_json::json!({"project_saved": true, "private_association_error": error.to_string()})
                            }
                        });
                    }
                }
            }
        }
        let manufacturing = manufacturing_status(client, false).await?;
        if verification.as_ref().is_some_and(|inspection| {
            manufacturing["artifact"]["hash"].as_str() != Some(inspection.record.hash.as_str())
        }) {
            verification = None;
        }
        let project = info(client).await?;
        let receipt = serde_json::json!({
            "operation": label, "elapsed_us": operation_started.elapsed().as_micros(), "project": project, "manufacturing": manufacturing,
            "storage_maintenance": storage_maintenance,
            "alternative": if label == "evaluate_alternative" { alternative_evaluation.as_ref().map(|evaluation| serde_json::json!({"context_hash":evaluation.context_hash,"captured_revision":evaluation.captured_revision,"record":evaluation.record,"report":evaluation.report,"changed_inputs":evaluation.changed_inputs,"changed_inputs_complete":evaluation.changed_inputs_complete,"duration_seconds":null})) } else { None },
            "hardware_association": if label == "save" { hardware_association.as_ref() } else { None },
            "preflight": if label == "preflight" { preflight_report.as_ref() } else { None },
            "process_resolution": process_resolution,
            "material_review": if label == "material_review" { material_review.as_ref() } else { None },
            "preflight_freshness": preflight_report.as_ref().map(|report|
                if report.input_revision == project.revision { "current" } else { "stale" })
        });
        if let Some(elapsed) = grouped_verify_elapsed {
            let mut verify_receipt = receipt.clone();
            verify_receipt["operation"] = serde_json::json!("verify");
            verify_receipt["elapsed_us"] = serde_json::json!(elapsed);
            verify_receipt["shared_replay_with"] = serde_json::json!("manufacturing_export");
            history.push(verify_receipt);
        }
        history.push(receipt);
    }
    let summary = geometry::scene(client, &session).await?;
    let (_, occurrences) = geometry::records(client, &summary).await?;
    let mut inspections = Vec::new();
    for (occurrence_id, face_id) in workflow.inspections {
        let occurrence = occurrences
            .iter()
            .find(|row| row.occurrence_id == occurrence_id)
            .ok_or("inspection occurrence not in project")?;
        let reference = FaceRef {
            session_id: session.clone(),
            scene_revision: summary.revision,
            occurrence_id,
            definition_id: occurrence.definition_id.clone(),
            face_id,
        };
        match geometry::control(
            client,
            GeometryCommand::InspectFace {
                reference: reference.clone(),
            },
        )
        .await?
        {
            GeometryResponse::FaceInspection { inspection } => {
                inspection.face.validate()?;
                inspection.provenance.validate()?;
                inspection.pose.validate()?;
                if inspection.reference != reference || inspection.pose != occurrence.pose {
                    return Err("face inspection reference/placement mismatch".into());
                }
                inspections.push(inspection);
            }
            _ => return Err("unexpected face inspection response".into()),
        }
    }
    let mut report = if summary.occurrence_count == 0 {
        serde_json::json!({
            "hello": client.hello(), "scene": summary, "occurrences": [], "definitions": [],
            "unique_mesh_bytes": 0, "unique_mesh_chunks": 0, "unique_mesh_vertices": 0,
            "unique_mesh_triangles": 0, "section": null,
        })
    } else {
        geometry::inspect(client, plane, output).await?
    };
    report["command"] = serde_json::json!("project");
    let project = info(client).await?;
    report["project"] = serde_json::to_value(&project)?;
    report["face_inspections"] = serde_json::to_value(inspections)?;
    report["operations"] = serde_json::json!(history);
    report["layout_proposals"] = serde_json::json!(layout_evidence);
    report["process_inspections"] = serde_json::json!(process_inspections);
    report["manufacturing"] = manufacturing_status(client, true).await?;
    report["manufacturing_options"] = serde_json::json!(option_evidence);
    report["alternative_evaluation"] = serde_json::to_value(alternative_evaluation)?;
    if let Some(review) = material_review {
        report["manufacturing"]["material_review_freshness"] =
            serde_json::json!(if review.input_revision == project.revision {
                "current"
            } else {
                "stale"
            });
        report["manufacturing"]["material_review"] = serde_json::to_value(review)?;
    }
    if let Some(preflight) = preflight_report {
        report["manufacturing"]["preflight_freshness"] =
            serde_json::json!(if preflight.input_revision == project.revision {
                "current"
            } else {
                "stale"
            });
        report["manufacturing"]["preflight"] = serde_json::to_value(preflight)?;
    }
    if let Some(inspection) = verification {
        if let Ok(intent) =
            serde_json::from_value::<ManufacturingIntent>(report["manufacturing"]["intent"].clone())
        {
            let filament_estimate = spiling_contracts::manufacturing::estimate_filament_mass(
                &intent,
                &inspection.report,
            );
            report["manufacturing"]["filament_estimate"] = serde_json::to_value(filament_estimate)?;
        }
        report["manufacturing"]["verified_artifact_hash"] =
            serde_json::json!(inspection.record.hash);
        report["manufacturing"]["verification"] = serde_json::to_value(inspection.report)?;
        report["manufacturing"]["provenance"] = serde_json::to_value(inspection.provenance)?;
        report["manufacturing"]["replay_display"] =
            serde_json::to_value(inspection.replay_display)?;
    }
    if let Some(export_evidence) = export_evidence {
        report["manufacturing_export"] = export_evidence;
    }
    if let Some(replay_evidence) = replay_evidence {
        report["manufacturing_replay"] = replay_evidence;
    }
    if let Some(evidence) = image_evidence {
        report["surface_image"] = evidence;
    }
    report["appearance"] = serde_json::json!(appearance_evidence);
    report["optical"] = serde_json::json!(optical_evidence);
    report["stock_matches"] = serde_json::json!(stock_evidence);
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parse_args(args: &[&str]) -> Result<Option<Options>, Error> {
        parse(args.iter().map(OsString::from), None, None)
    }
    #[test]
    fn one_step_flags_order_printer_then_defaults_and_reject_stray_quality() {
        let options = parse_args(&[
            "create",
            "p.spil",
            "--import",
            "part.step",
            "--printer",
            "mk4s",
            "--quality",
            "fine",
            "--material",
            "petg",
            "--supports",
            "off",
            "--compile",
        ])
        .unwrap()
        .unwrap();
        let Command::Project { workflow, .. } = options.command else {
            panic!("project expected")
        };
        assert!(matches!(
            workflow.operations.as_slice(),
            [
                Operation::Import(..),
                Operation::Printer(p),
                Operation::Defaults(
                    m,
                    QualityPreset::Fine,
                    Some(SupportChoice::Off),
                    None,
                    PrintPriority::Balanced,
                ),
                Operation::Compile,
                Operation::Save(_),
            ] if p == "mk4s" && m == "petg"
        ));
        for (args, style) in [
            (
                &["create", "p.spil", "--fill-plate", "1", "5"][..],
                LayoutStyle::Balanced,
            ),
            (
                &[
                    "create",
                    "p.spil",
                    "--layout-style",
                    "dense",
                    "--fill-plate",
                    "1",
                    "5",
                ][..],
                LayoutStyle::Dense,
            ),
        ] {
            let Command::Project { workflow, .. } = parse_args(args).unwrap().unwrap().command
            else {
                panic!("project expected")
            };
            assert!(matches!(
                &workflow.operations[0],
                Operation::PrepareLayout(request) if request.style == style
            ));
        }
        assert!(parse_args(&["create", "p.spil", "--layout-style", "packed"]).is_err());
        let options = parse_args(&["create", "p.spil", "--material", "pla"])
            .unwrap()
            .unwrap();
        let Command::Project { workflow, .. } = options.command else {
            panic!("project expected")
        };
        assert!(matches!(
            workflow.operations[0],
            Operation::Defaults(
                _,
                QualityPreset::Standard,
                None,
                None,
                PrintPriority::Balanced,
            )
        ));
        let options = parse_args(&[
            "create",
            "p.spil",
            "--printer",
            "bambulab.a1.04",
            "--material",
            "pla",
            "--support-interface-material",
            "petg",
        ])
        .unwrap()
        .unwrap();
        let Command::Project { workflow, .. } = options.command else {
            panic!("project expected")
        };
        assert!(matches!(
            workflow.operations.as_slice(),
            [
                Operation::Printer(_),
                Operation::Defaults(
                    m,
                    QualityPreset::Standard,
                    None,
                    Some(si),
                    PrintPriority::Balanced,
                ),
                Operation::Save(_),
            ] if m == "pla" && si == "petg"
        ));
        let options = parse_args(&[
            "create",
            "p.spil",
            "--material",
            "pla",
            "--priority",
            "surface",
        ])
        .unwrap()
        .unwrap();
        let Command::Project { workflow, .. } = options.command else {
            panic!("project expected")
        };
        assert!(matches!(
            workflow.operations[0],
            Operation::Defaults(
                _,
                QualityPreset::Standard,
                None,
                None,
                PrintPriority::Surface,
            )
        ));
        assert!(
            parse_args(&[
                "create",
                "p.spil",
                "--material",
                "pla",
                "--priority",
                "warp"
            ])
            .is_err()
        );
        for bad in [
            &["create", "p.spil", "--quality", "fine"][..],
            &["create", "p.spil", "--support-interface-material", "petg"],
            &[
                "create",
                "p.spil",
                "--material",
                "pla",
                "--quality",
                "ultra",
            ],
            &[
                "create",
                "p.spil",
                "--material",
                "pla",
                "--supports",
                "maybe",
            ],
            &[
                "create",
                "p.spil",
                "--material",
                "pla",
                "--quality",
                "fine",
                "--quality",
                "draft",
            ],
            &["inspect", "p.spil", "--material", "pla"],
            &["inspect", "p.spil", "--printer", "mk4s"],
            &["--list-printers", "--import"],
        ] {
            assert!(parse_args(bad).is_err(), "{bad:?}");
        }
        let options = parse_args(&["--list-printers", "--list-materials"])
            .unwrap()
            .unwrap();
        let Command::Project { workflow, .. } = options.command else {
            panic!("project expected")
        };
        assert_eq!(workflow.mode, "list");
        assert!(matches!(
            workflow.operations.as_slice(),
            [Operation::ListPrinters, Operation::ListMaterials]
        ));
        assert!(parse_args(&["inspect", "p.spil", "--list-materials"]).is_ok());
    }
    #[test]
    fn alternative_flags_are_ordered_and_only_evaluation_is_read_only_safe() {
        let hash = "a".repeat(64);
        let options = parse_args(&[
            "inspect",
            "project.spil",
            "--options",
            "--get-option",
            &hash,
            "--compare-option",
            &hash,
        ])
        .unwrap()
        .unwrap();
        let Command::Project { workflow, .. } = options.command else {
            panic!("project expected")
        };
        assert!(matches!(
            workflow.operations.as_slice(),
            [
                Operation::ListOptions,
                Operation::GetOption(_),
                Operation::EvaluateOption(_)
            ]
        ));
        for flags in [
            ["--keep-option", "name"],
            ["--apply-option", hash.as_str()],
            ["--remove-option", hash.as_str()],
        ] {
            assert!(parse_args(&["inspect", "project.spil", flags[0], flags[1]]).is_err());
        }
        assert!(
            parse_args(&["inspect", "project.spil", "--compare-option", "not-a-hash"]).is_err()
        );
    }
    #[test]
    fn storage_flags_are_ordered_and_stats_alone_is_read_only_safe() {
        let options = parse_args(&[
            "open",
            "project.spil",
            "--storage-stats",
            "--collect-unreachable",
            "--compact-to",
            "new.spil",
        ])
        .unwrap()
        .unwrap();
        let Command::Project { workflow, .. } = options.command else {
            panic!("project workflow")
        };
        assert!(matches!(
            workflow.operations.as_slice(),
            [
                Operation::StorageMaintenance(StorageMaintenanceAction::Stats, None),
                Operation::StorageMaintenance(StorageMaintenanceAction::CollectUnreachable, None),
                Operation::StorageMaintenance(StorageMaintenanceAction::CompactToNew, Some(_)),
            ]
        ));
        assert!(parse_args(&["inspect", "project.spil", "--storage-stats"]).is_ok());
        assert!(parse_args(&["inspect", "project.spil", "--collect-unreachable"]).is_err());
        assert!(parse_args(&["inspect", "project.spil", "--compact-to", "new.spil"]).is_err());
        assert!(parse_args(&["open", "project.spil", "--compact-to"]).is_err());
    }
    #[test]
    fn appearance_readonly_flags_and_literal_selection_keys_are_ordered() {
        let options = parse_args(&[
            "inspect",
            "project",
            "--appearance-compare",
            "--appearance-report",
            "new.json",
        ])
        .unwrap()
        .unwrap();
        let Command::Project {
            workflow,
            appearance_report_output,
            ..
        } = options.command
        else {
            panic!("project workflow");
        };
        assert!(matches!(
            workflow.operations.as_slice(),
            [Operation::AppearanceCompare, Operation::AppearanceReport,]
        ));
        assert_eq!(appearance_report_output, Some(PathBuf::from("new.json")));
        for flags in [
            vec!["--appearance-palette", "palette.json"],
            vec!["--appearance-accept", "none"],
            vec!["--appearance-accept-report"],
        ] {
            let mut args = vec!["inspect", "project"];
            args.extend(flags);
            assert!(
                parse_args(&args)
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("read-only")
            );
        }
        let options = parse_args(&[
            "open",
            "project",
            "--appearance-compare",
            "--appearance-accept",
            "none",
            "--appearance-accept-report",
            "--undo",
            "--redo",
            "--save",
        ])
        .unwrap()
        .unwrap();
        let Command::Project { workflow, .. } = options.command else {
            panic!("project workflow");
        };
        let [
            Operation::AppearanceCompare,
            Operation::AppearanceAccept(Some(key)),
            Operation::AppearanceAccept(None),
            Operation::Undo,
            Operation::Redo,
            Operation::Save(None),
        ] = workflow.operations.as_slice()
        else {
            panic!("ordered appearance operations");
        };
        assert_eq!(key, "none");
    }
    #[test]
    fn box_process_arguments_are_explicit_typed_ordered_and_readonly_safe() {
        let flags = [
            "--process-set-box",
            "1",
            "occurrence",
            "-1",
            "-2",
            "-3",
            "4",
            "5",
            "6",
            "0.6",
            "none",
        ];
        for (permission, expected) in [
            ("none", None),
            (
                "separator-wall",
                Some(ProcessInterfacePermission::SeparatorWall),
            ),
            (
                "horizontal-diaphragm:0.23",
                Some(ProcessInterfacePermission::HorizontalDiaphragm { thickness_mm: 0.23 }),
            ),
        ] {
            let mut args = vec!["open", "project"];
            args.extend(flags);
            *args.last_mut().unwrap() = permission;
            args.extend(["--undo", "--redo"]);
            let options = parse_args(&args).unwrap().unwrap();
            let Command::Project { workflow, .. } = options.command else {
                panic!("expected project command");
            };
            let [
                Operation::ProcessSetBox {
                    occurrence,
                    scope,
                    min,
                    max,
                    fraction,
                    interface,
                },
                Operation::Undo,
                Operation::Redo,
            ] = workflow.operations.as_slice()
            else {
                panic!("expected ordered typed box edit and history");
            };
            assert_eq!(occurrence.get(), 1);
            assert_eq!(*scope, SurfaceScopeKind::Occurrence);
            assert_eq!(*min, [-1.0, -2.0, -3.0]);
            assert_eq!(*max, [4.0, 5.0, 6.0]);
            assert_eq!(*fraction, 0.6);
            assert_eq!(*interface, expected);
        }
        for (index, invalid) in [
            (1, "0"),
            (2, "face"),
            (3, "NaN"),
            (4, "inf"),
            (5, "-inf"),
            (6, "-1"),
            (7, "-3"),
            (8, "-3"),
            (9, "0"),
            (9, "1.01"),
            (9, "NaN"),
            (10, "true"),
            (10, "--approve-separator"),
            (10, "horizontal-diaphragm"),
            (10, "horizontal-diaphragm:"),
            (10, "horizontal-diaphragm:0"),
            (10, "horizontal-diaphragm:-0.1"),
            (10, "horizontal-diaphragm:NaN"),
            (10, "horizontal-diaphragm:inf"),
            (10, "horizontal-diaphragm:-inf"),
            (10, "horizontal-diaphragm:abc"),
        ] {
            let mut args = vec!["open", "project"];
            let mut invalid_flags = flags;
            invalid_flags[index] = invalid;
            args.extend(invalid_flags);
            assert!(parse_args(&args).is_err(), "{args:?}");
        }
        let mut missing_permission = vec!["open", "project"];
        missing_permission.extend(&flags[..flags.len() - 1]);
        assert!(parse_args(&missing_permission).is_err());
        for mode in ["inspect", "open"] {
            let mut args = vec![mode, "project"];
            args.extend(flags);
            if mode == "open" {
                args.push("--read-only");
            }
            assert!(
                parse_args(&args)
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("read-only")
            );
        }
    }
    #[test]
    fn process_arguments_reject_invalid_authoring_and_allow_readonly_resolution() {
        for flags in [
            vec!["--process-set", "1", "definition", "0"],
            vec!["--process-set", "1", "occurrence", "1.01"],
            vec!["--process-set", "1", "occurrence", "NaN"],
            vec!["--process-set", "1", "occurrence", "inf"],
            vec!["--process-set", "0", "occurrence", "0.2"],
            vec!["--process-set", "1", "face", "0.2"],
            vec!["--process-reset", "1", "face"],
            vec![
                "--process-edit",
                r#"{"op":"add_layer","scope":{"kind":"definition","definition_id":"invalid"},"selector":{"kind":"face"},"action":{"kind":"erase"}}"#,
            ],
            vec!["--process-edit", r#"{"op":"remove_layer","layer_id":0}"#],
            vec!["--process-resolve", "0"],
        ] {
            let mut args = vec!["open", "project"];
            args.extend(flags);
            assert!(parse_args(&args).is_err(), "{args:?}");
        }
        for flags in [
            vec!["--process-set", "1", "definition", "0.2"],
            vec!["--process-reset", "1", "occurrence"],
            vec!["--process-edit", r#"{"op":"remove_layer","layer_id":1}"#],
        ] {
            for mode in ["inspect", "open"] {
                let mut args = vec![mode, "project"];
                args.extend(flags.iter().copied());
                if mode == "open" {
                    args.push("--read-only");
                }
                assert!(
                    parse_args(&args)
                        .err()
                        .unwrap()
                        .to_string()
                        .contains("read-only")
                );
            }
        }
        assert!(
            parse_args(&["inspect", "project", "--process-resolve", "1"])
                .unwrap()
                .is_some()
        );
        assert!(
            parse_args(&["open", "project", "--process-set", "1", "definition", "1"])
                .unwrap()
                .is_some()
        );
    }
    #[test]
    fn image_flags_validate_before_spawn_and_export_is_readonly_safe() {
        let parameters = r#"{"depth_mm":0.08,"u_repeats":2,"u_phase_fraction":0.137,"z_period_mm":3.7,"z_phase_mm":0.213,"edge_margin_mm":1,"vertical_error_mm":0.01}"#;
        assert!(
            parse_args(&[
                "inspect",
                "project",
                "--surface-image",
                "1",
                "step:1",
                "definition",
                "image.png",
                parameters
            ])
            .is_err()
        );
        assert!(
            parse_args(&[
                "open",
                "project",
                "--surface-image",
                "1",
                "step:1",
                "definition",
                "image.png",
                "{}"
            ])
            .is_err()
        );
        let hash = "a".repeat(64);
        assert!(
            parse_args(&[
                "inspect",
                "project",
                "--surface-image-out",
                &hash,
                "fresh.pgm"
            ])
            .unwrap()
            .is_some()
        );
        assert!(
            parse_args(&[
                "inspect",
                "project",
                "--surface-image-out",
                "invalid",
                "fresh.pgm"
            ])
            .is_err()
        );
        let options = parse_args(&[
            "open",
            "project",
            "--surface-image",
            "1",
            "step:1",
            "definition",
            "image.png",
            parameters,
            "--undo",
            "--redo",
        ])
        .unwrap()
        .unwrap();
        let Command::Project { workflow, .. } = options.command else {
            panic!("project workflow");
        };
        assert!(matches!(
            workflow.operations.as_slice(),
            [
                Operation::SurfaceImage(..),
                Operation::Undo,
                Operation::Redo
            ]
        ));
    }
    #[cfg(unix)]
    #[test]
    fn image_source_keeps_native_non_utf8_bytes() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let source = OsString::from_vec(b"image-\xff.png".to_vec());
        let parameters = r#"{"depth_mm":0.08,"u_repeats":2,"u_phase_fraction":0.137,"z_period_mm":3.7,"z_phase_mm":0.213,"edge_margin_mm":1,"vertical_error_mm":0.01}"#;
        let mut args: Vec<OsString> = [
            "open",
            "project",
            "--surface-image",
            "1",
            "step:1",
            "definition",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        args.push(source.clone());
        args.push(parameters.into());
        let options = parse(args.into_iter(), None, None).unwrap().unwrap();
        let Command::Project { workflow, .. } = options.command else {
            panic!("project workflow");
        };
        let Operation::SurfaceImage(_, _, _, native, _) = &workflow.operations[0] else {
            panic!("image operation");
        };
        assert_eq!(
            native,
            &NativePath::from_os_str(std::ffi::OsStr::from_bytes(source.as_bytes())).unwrap()
        );
    }
    #[test]
    fn authoring_is_validated_before_child_spawn() {
        assert!(parse_args(&["open", "project", "--pose", "0", "{}"]).is_err());
        assert!(
            parse_args(&[
                "open",
                "project",
                "--pose",
                "1",
                r#"{"translation_mm":[0,0,0],"rotation_xyzw":[0,0,0,0]}"#
            ])
            .is_err()
        );
        assert!(parse_args(&["inspect", "project", "--undo"]).is_err());
        assert!(parse_args(&["open", "project", "--add", "bad", "{}"]).is_err());
        assert!(parse_args(&["create", "project", "--section", "0,0,0:0,0,0"]).is_err());
    }
    #[test]
    fn surface_flags_are_ordered_typed_and_rejected_read_only_before_spawn() {
        let options = parse_args(&[
            "open",
            "project",
            "--surface-finish",
            "1",
            "step:1",
            "definition",
            r#"{"kind":"smooth"}"#,
            "--surface-finish-enabled",
            "1",
            "false",
            "--remove-surface-finish",
            "1",
        ])
        .unwrap()
        .unwrap();
        let Command::Project { workflow, .. } = options.command else {
            panic!("project");
        };
        assert!(matches!(
            workflow.operations.as_slice(),
            [
                Operation::SurfaceFinish(_, _, SurfaceScopeKind::Definition, SurfaceFinish::Smooth),
                Operation::SurfaceFinishEnabled(_, false),
                Operation::RemoveSurfaceFinish(_),
            ]
        ));
        let options = parse_args(&[
            "open",
            "project",
            "--surface-finish",
            "1",
            "step:1",
            "occurrence",
            r#"{"kind":"cylindrical_ribs","depth_mm":0.1,"rib_count":12,"phase_fraction":0.25}"#,
        ])
        .unwrap()
        .unwrap();
        let Command::Project { workflow, .. } = options.command else {
            panic!("project");
        };
        assert!(matches!(
            workflow.operations.as_slice(),
            [Operation::SurfaceFinish(
                _,
                _,
                SurfaceScopeKind::Occurrence,
                SurfaceFinish::CylindricalRibs { rib_count: 12, .. }
            ),]
        ));
        for flags in [
            vec![
                "--surface-finish",
                "1",
                "step:1",
                "occurrence",
                r#"{"kind":"smooth"}"#,
            ],
            vec!["--surface-finish-enabled", "1", "true"],
            vec!["--remove-surface-finish", "1"],
        ] {
            let mut args = vec!["open", "project"];
            args.extend(flags);
            args.push("--read-only");
            assert!(parse_args(&args).is_err());
        }
        for flags in [
            vec![
                "--surface-finish",
                "0",
                "step:1",
                "occurrence",
                r#"{"kind":"smooth"}"#,
            ],
            vec![
                "--surface-finish",
                "1",
                "step:1",
                "both",
                r#"{"kind":"smooth"}"#,
            ],
            vec![
                "--surface-finish",
                "1",
                "step:1",
                "occurrence",
                r#"{"kind":"vertical_ribs","depth_mm":0,"pitch_mm":2,"edge_margin_mm":0.8,"phase_mm":0}"#,
            ],
            vec![
                "--surface-finish",
                "1",
                "step:1",
                "occurrence",
                r#"{"kind":"cylindrical_ribs","depth_mm":0.1,"rib_count":1,"phase_fraction":0}"#,
            ],
            vec![
                "--surface-finish",
                "1",
                "step:1",
                "occurrence",
                r#"{"kind":"cylindrical_ribs","depth_mm":0.1,"rib_count":12,"phase_fraction":1}"#,
            ],
            vec!["--surface-finish-enabled", "1", "yes"],
            vec!["--remove-surface-finish", "0"],
        ] {
            let mut args = vec!["open", "project"];
            args.extend(flags);
            assert!(parse_args(&args).is_err());
        }
    }
    #[test]
    fn material_inspection_is_read_only_and_selection_remains_an_edit() {
        let options = parse_args(&[
            "inspect",
            "project",
            "--material-inspect",
            "--material-search",
            "pctg",
            "--material-page",
            "4",
        ])
        .unwrap()
        .unwrap();
        let Command::Project { workflow, .. } = options.command else {
            panic!("project")
        };
        assert!(matches!(
            workflow.operations.as_slice(),
            [
                Operation::MaterialReview(_),
                Operation::MaterialSearch(_),
                Operation::MaterialPage(4)
            ]
        ));
        assert!(parse_args(&["inspect", "project", "--material-select", "profile", "1"]).is_err());
        assert!(parse_args(&["inspect", "project", "--material-page", "17"]).is_err());
    }

    #[test]
    fn infill_selection_is_ordered_and_validated_before_engine_spawn() {
        let options = parse_args(&[
            "create",
            "part.spil",
            "--material",
            "pla",
            "--infill",
            "gyroid",
            "--infill-percent",
            "12.5",
            "--compile",
        ])
        .unwrap()
        .unwrap();
        let Command::Project { workflow, .. } = options.command else {
            panic!("expected project workflow");
        };
        assert!(matches!(workflow.operations.as_slice(), [
            Operation::Defaults(..),
            Operation::Infill(Some(SparseInfillPolicy::Gyroid), None),
            Operation::Infill(None, Some(fraction)),
            Operation::Compile,
            Operation::Save(_),
        ] if *fraction == 0.125));
        for percent in ["-1", "101", "NaN", "inf"] {
            assert!(parse_args(&["edit", "part.spil", "--infill-percent", percent]).is_err());
        }
        assert!(parse_args(&["edit", "part.spil", "--infill", "unknown"]).is_err());
        assert!(parse_args(&["inspect", "part.spil", "--infill", "gyroid"]).is_err());
        assert!(
            parse_args(&["open", "part.spil", "--infill-percent", "15", "--read-only"]).is_err()
        );
    }

    #[test]
    fn manufacturing_flags_are_ordered_and_read_only_replay_is_allowed() {
        let options = parse_args(&[
            "open",
            "project",
            "--read-only",
            "--verify",
            "--manufacturing-out",
            "new-output",
        ])
        .unwrap()
        .unwrap();
        let Command::Project {
            workflow,
            manufacturing_output,
            ..
        } = options.command
        else {
            panic!("expected project command");
        };
        assert!(matches!(
            workflow.operations.as_slice(),
            [Operation::VerifyAndExportManufacturing]
        ));
        assert_eq!(manufacturing_output.unwrap(), PathBuf::from("new-output"));
        assert!(parse_args(&["inspect", "project", "--compile"]).is_err());
        assert!(parse_args(&["open", "project", "--compile", "--read-only"]).is_err());
        assert!(
            parse_args(&[
                "inspect",
                "project",
                "--manufacturing-out",
                "one",
                "--manufacturing-out",
                "two",
            ])
            .is_err()
        );
        let options = parse_args(&["edit", "project", "--compile", "--verify"])
            .unwrap()
            .unwrap();
        let Command::Project { workflow, .. } = options.command else {
            panic!("expected project command");
        };
        assert!(matches!(
            workflow.operations.as_slice(),
            [Operation::Compile, Operation::Verify, Operation::Save(None)]
        ));
        let options = parse_args(&["inspect", "project", "--replay-out", "motion.splr"])
            .unwrap()
            .unwrap();
        let Command::Project {
            workflow,
            replay_output,
            ..
        } = options.command
        else {
            panic!("expected project command")
        };
        assert!(matches!(
            workflow.operations.as_slice(),
            [Operation::ExportReplay]
        ));
        assert_eq!(replay_output.unwrap(), PathBuf::from("motion.splr"));
        assert!(parse_args(&["inspect", "project", "--replay-out"]).is_err());
        assert!(
            parse_args(&[
                "inspect",
                "project",
                "--replay-out",
                "one",
                "--replay-out",
                "two"
            ])
            .is_err()
        );
        assert!(parse_args(&["edit", "project", "--replay-out", "motion.splr"]).is_err());
    }

    #[test]
    fn only_adjacent_verify_before_read_only_export_shares_replay() {
        use Operation::{ExportManufacturing, Preflight, Verify, VerifyAndExportManufacturing};

        let operations = |args: &[&str]| {
            let options = parse_args(args).unwrap().unwrap();
            let Command::Project { workflow, .. } = options.command else {
                panic!("expected project command");
            };
            workflow.operations
        };
        assert!(matches!(
            operations(&["inspect", "p", "--manufacturing-out", "out", "--verify"]).as_slice(),
            [ExportManufacturing, Verify]
        ));
        assert!(matches!(
            operations(&[
                "inspect",
                "p",
                "--verify",
                "--preflight",
                "--manufacturing-out",
                "out"
            ])
            .as_slice(),
            [Verify, Preflight, ExportManufacturing]
        ));
        assert!(matches!(
            operations(&["open", "p", "--verify", "--manufacturing-out", "out"]).as_slice(),
            [Verify, ExportManufacturing]
        ));
        assert!(matches!(
            operations(&[
                "inspect",
                "p",
                "--verify",
                "--verify",
                "--manufacturing-out",
                "out"
            ])
            .as_slice(),
            [Verify, VerifyAndExportManufacturing]
        ));
        assert!(matches!(
            operations(&["inspect", "p", "--verify"]).as_slice(),
            [Verify]
        ));
    }

    #[test]
    fn preflight_is_read_only_but_bed_preparation_is_an_ordered_edit() {
        let options = parse_args(&["inspect", "project", "--preflight"])
            .unwrap()
            .unwrap();
        let Command::Project { workflow, .. } = options.command else {
            panic!("project expected")
        };
        assert!(matches!(
            workflow.operations.as_slice(),
            [Operation::Preflight]
        ));
        for flag in ["--place-on-bed", "--center-on-bed", "--auto-orient"] {
            assert!(parse_args(&["inspect", "project", flag, "1"]).is_err());
            assert!(parse_args(&["open", "project", flag, "0"]).is_err());
            assert!(parse_args(&["open", "project", flag]).is_err());
        }
        assert!(parse_args(&["inspect", "project", "--auto-orient-all"]).is_err());
        let options = parse_args(&[
            "edit",
            "project",
            "--place-on-bed",
            "1",
            "--center-on-bed",
            "2",
            "--auto-orient",
            "3",
            "--auto-orient-all",
            "--preflight",
            "--compile",
            "--verify",
        ])
        .unwrap()
        .unwrap();
        let Command::Project { workflow, .. } = options.command else {
            panic!("project expected")
        };
        assert!(matches!(
            workflow.operations.as_slice(),
            [
                Operation::PlaceOnBed(Some(_), false, false),
                Operation::PlaceOnBed(Some(_), true, false),
                Operation::PlaceOnBed(Some(_), false, true),
                Operation::PlaceOnBed(None, false, true),
                Operation::Preflight,
                Operation::Compile,
                Operation::Verify,
                Operation::Save(None)
            ]
        ));
    }

    #[test]
    fn intent_json_preserves_consumed_policies_and_rejects_missing_or_invalid_choices() {
        let root = env::temp_dir().join(format!("spiling-policies-{}", SessionId::new().as_str()));
        std::fs::create_dir(&root).unwrap();
        let file = root.join("intent.json");
        let mut intent = decode_intent(include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/manufacturing/solid-fill.intent.json"
        )))
        .unwrap();
        intent.recipe.seam_policy =
            spiling_contracts::manufacturing::SeamPolicy::PreferredBuildDirection {
                xy: [0.6, -0.8],
            };
        intent.recipe.rectilinear_axis = spiling_contracts::manufacturing::RectilinearAxisPolicy::Y;
        let load = || {
            parse(
                [
                    OsString::from("open"),
                    OsString::from("project"),
                    OsString::from("--intent"),
                    file.as_os_str().to_os_string(),
                ]
                .into_iter(),
                None,
                None,
            )
        };
        let original = serde_json::to_value(&intent).unwrap();
        std::fs::write(&file, serde_json::to_vec(&intent).unwrap()).unwrap();
        let Command::Project { workflow, .. } = load().unwrap().unwrap().command else {
            panic!("project expected");
        };
        let [Operation::Intent(received)] = workflow.operations.as_slice() else {
            panic!("existing typed intent operation expected");
        };
        assert_eq!(received.as_ref(), &intent);
        for field in ["seam_policy", "rectilinear_axis"] {
            let mut missing = original.clone();
            missing["recipe"].as_object_mut().unwrap().remove(field);
            std::fs::write(&file, serde_json::to_vec(&missing).unwrap()).unwrap();
            assert!(load().is_err(), "{field}");
        }
        for (field, policy) in [
            ("seam_policy", serde_json::json!({"kind":"unknown"})),
            ("rectilinear_axis", serde_json::json!("unknown")),
        ] {
            let mut invalid = original.clone();
            invalid["recipe"][field] = policy;
            std::fs::write(&file, serde_json::to_vec(&invalid).unwrap()).unwrap();
            assert!(load().is_err(), "{field}");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn intent_json_beyond_one_control_frame_is_admitted_for_staged_transfer() {
        let root = env::temp_dir().join(format!("spiling-intent-{}", SessionId::new().as_str()));
        std::fs::create_dir(&root).unwrap();
        let file = root.join("intent.json");
        let mut contents = vec![b' '; MAX_PROFILE_JSON_BYTES as usize];
        contents.extend_from_slice(include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/manufacturing/solid-fill.intent.json"
        )));
        std::fs::write(&file, contents).unwrap();
        assert!(
            parse(
                [
                    OsString::from("open"),
                    OsString::from("project"),
                    OsString::from("--intent"),
                    file.into_os_string(),
                ]
                .into_iter(),
                None,
                None
            )
            .is_ok()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn parse_reload_face_rules_auto_orient_and_lan_delivery_flags_and_rejects_malformed() {
        let parse_args = |args: &[&str]| parse(args.iter().map(OsString::from), None, None);
        let def_hex = "a".repeat(64);
        let face_42 = FaceId::from_step_entity(42).unwrap();
        let face_43 = FaceId::from_step_entity(43).unwrap();
        let parsed = parse_args(&[
            "edit",
            "part.spil",
            "--reload-preview",
            &format!("{def_hex}=v2.step"),
            "--confirm-ambiguous",
            "--face-rule",
            &format!("1:{}:cosmetic", face_42.as_str()),
            "--face-rule",
            &format!("1:{}:reinforce=5", face_43.as_str()),
            "--clear-face-rules",
            "--load-axis",
            "0,1,0",
            "--propose-orientations",
            "1",
            "--orient-goal",
            "1:strongest",
            "--start-print",
            "--send-filename",
            "bracket.gcode",
            "--send-moonraker",
            "192.168.1.50:7125",
        ])
        .unwrap()
        .unwrap();
        let Command::Project { workflow, .. } = parsed.command else {
            panic!("project expected");
        };
        assert!(workflow.operations.iter().any(|op| matches!(
            op,
            Operation::ReloadDefinition {
                definition_id: Some(_),
                preview_only: true,
                confirm_ambiguous: true,
                ..
            }
        )));
        assert!(workflow.operations.iter().any(|op| matches!(
            op,
            Operation::AddFaceRule(rule) if rule.kind == FaceRuleKind::CosmeticNoSeam
        )));
        assert!(workflow.operations.iter().any(|op| matches!(
            op,
            Operation::AddFaceRule(rule) if rule.kind == FaceRuleKind::Reinforce { extra_perimeters: 5 }
        )));
        assert!(
            workflow
                .operations
                .iter()
                .any(|op| matches!(op, Operation::ClearFaceRules(None)))
        );
        assert!(workflow.operations.iter().any(|op| matches!(
            op,
            Operation::ProposeOrientations(occ, Some([0.0, 1.0, 0.0])) if occ.get() == 1
        )));
        assert!(workflow.operations.iter().any(|op| matches!(
            op,
            Operation::OrientGoal(occ, OrientationGoal::StrongestLoadAxis, Some([0.0, 1.0, 0.0]))
                if occ.get() == 1
        )));

        // Lay-flat-face and opt-in --repair-mesh parsing.
        let lay_arg = format!("1:{}", face_42.as_str());
        let repair_and_lay = parse_args(&[
            "create",
            "repaired.spil",
            "--repair-mesh",
            "--import",
            "mesh.stl",
            "--lay-flat-face",
            &lay_arg,
        ])
        .unwrap()
        .unwrap();
        let Command::Project {
            workflow: repair_wf,
            ..
        } = repair_and_lay.command
        else {
            panic!("project expected");
        };
        assert!(repair_wf.operations.iter().any(|op| matches!(
            op,
            Operation::Import(_, opts) if opts.repair_mesh
        )));
        assert!(repair_wf.operations.iter().any(|op| matches!(
            op,
            Operation::LayFlatFace(occ, face) if occ.get() == 1 && *face == face_42
        )));
        assert!(workflow.operations.iter().any(|op| matches!(
            op,
            Operation::SendToPrinter {
                target: spiling_contracts::native::PrinterDeliveryTarget::Moonraker {
                    target: t,
                    ..
                },
                filename,
                ..
            } if t.host == "192.168.1.50" && t.port == 7125 && t.start_print && !t.use_tls && filename == "bracket.gcode"
        )));

        // Bambu LAN delivery with explicit access code & custom ports.
        let bambu = parse_args(&[
            "open",
            "part.spil",
            "--access-code",
            "12345678",
            "--ftps-port",
            "9990",
            "--mqtt-port",
            "8884",
            "--send-bambu-lan",
            "192.168.1.60:01P00A000000001",
        ])
        .unwrap()
        .unwrap();
        let Command::Project { workflow, .. } = bambu.command else {
            panic!("project expected");
        };
        assert!(workflow.operations.iter().any(|op| matches!(
            op,
            Operation::SendToPrinter {
                target: spiling_contracts::native::PrinterDeliveryTarget::BambuLan {
                    target,
                    access_code,
                },
                ..
            } if target.host == "192.168.1.60"
                && target.serial == "01P00A000000001"
                && target.ftps_port == 9990
                && target.mqtt_port == 8884
                && access_code == "12345678"
        )));

        // PrusaLink LAN delivery with HTTPS, API key, and storage root.
        let prusa = parse_args(&[
            "open",
            "part.spil",
            "--api-key",
            "prusa-key-99",
            "--prusalink-storage",
            "usb",
            "--start-print",
            "--send-prusalink",
            "https://mk4s.local",
        ])
        .unwrap()
        .unwrap();
        let Command::Project { workflow, .. } = prusa.command else {
            panic!("project expected");
        };
        assert!(workflow.operations.iter().any(|op| matches!(
            op,
            Operation::SendToPrinter {
                target: spiling_contracts::native::PrinterDeliveryTarget::PrusaLink {
                    target,
                    api_key,
                },
                ..
            } if target.host == "mk4s.local"
                && target.port == 443
                && target.storage == "usb"
                && target.use_tls
                && target.start_print
                && api_key == "prusa-key-99"
        )));

        // OctoPrint LAN delivery, AMS occurrence slot, and support tuning flags.
        let octo = parse_args(&[
            "open",
            "part.spil",
            "--ams-slot",
            "2:1",
            "--support-build-plate-only",
            "--support-overhang-angle",
            "55",
            "--api-key",
            "octo-key-42",
            "--start-print",
            "--send-octoprint",
            "http://octopi.local:5000",
        ])
        .unwrap()
        .unwrap();
        let Command::Project { workflow, .. } = octo.command else {
            panic!("project expected");
        };
        assert!(workflow.operations.iter().any(|op| matches!(
            op,
            Operation::AmsOccurrenceSlot(occ, 1) if occ.get() == 2
        )));
        assert!(workflow.operations.iter().any(|op| matches!(
            op,
            Operation::SupportTuning {
                build_plate_only: Some(true),
                overhang_threshold_deg: None
            }
        )));
        assert!(workflow.operations.iter().any(|op| matches!(
            op,
            Operation::SupportTuning {
                build_plate_only: None,
                overhang_threshold_deg: Some(deg)
            } if (*deg - 55.0).abs() < 1e-9
        )));
        assert!(workflow.operations.iter().any(|op| matches!(
            op,
            Operation::SendToPrinter {
                target: spiling_contracts::native::PrinterDeliveryTarget::OctoPrint {
                    target,
                    api_key,
                },
                ..
            } if target.host == "octopi.local"
                && target.port == 5000
                && !target.use_tls
                && target.start_print
                && api_key == "octo-key-42"
        )));

        // Wave 5 CLI parity: scoped --clear-face-rules OCC, RFC 16 physics flags, IPv6 LAN & --send-timeout.
        let wave5 = parse_args(&[
            "open",
            "part.spil",
            "--clear-face-rules",
            "2",
            "--wall-order",
            "outer-first",
            "--scarf-seam",
            "smooth",
            "--ironing",
            "on",
            "--xy-scale",
            "1.003",
            "--z-scale",
            "1.002",
            "--send-moonraker",
            "http://[::1]:7125",
            "--send-timeout",
            "120",
        ])
        .unwrap()
        .unwrap();
        let Command::Project { workflow, .. } = wave5.command else {
            panic!("project expected");
        };
        assert!(workflow.operations.iter().any(|op| matches!(
            op,
            Operation::ClearFaceRules(Some(occ)) if occ.get() == 2
        )));
        assert!(workflow.operations.iter().any(|op| matches!(
            op,
            Operation::RecipePhysics(p) if p.wall_order == Some(WallOrderPolicy::OuterFirst)
        )));
        assert!(workflow.operations.iter().any(|op| matches!(
            op,
            Operation::RecipePhysics(p) if p.z_scale_factor.is_some_and(|v| (v - 1.002).abs() < 1e-9)
        )));
        assert!(workflow.operations.iter().any(|op| matches!(
            op,
            Operation::SendToPrinter {
                target: spiling_contracts::native::PrinterDeliveryTarget::Moonraker { target, .. },
                timeout_seconds: 120,
                ..
            } if target.host == "::1" && target.port == 7125
        )));

        // Wave 6 CLI parity: layer pauses, manual filament swaps, and spool cost.
        let wave6 = parse_args(&[
            "open",
            "part.spil",
            "--pause-at-layer",
            "4:Insert M3 nut",
            "--filament-change-at-layer",
            "12:Swap to white PLA",
            "--clear-layer-pauses",
            "--filament-cost-per-kg",
            "24.50",
        ])
        .unwrap()
        .unwrap();
        let Command::Project { workflow, .. } = wave6.command else {
            panic!("project expected");
        };
        assert!(workflow.operations.iter().any(|op| matches!(
            op,
            Operation::AddLayerPause(lp)
                if lp.layer_index == 4
                    && lp.kind == LayerPauseKind::Pause
                    && lp.message.as_deref() == Some("Insert M3 nut")
        )));
        assert!(workflow.operations.iter().any(|op| matches!(
            op,
            Operation::AddLayerPause(lp)
                if lp.layer_index == 12
                    && lp.kind == LayerPauseKind::FilamentChange
                    && lp.message.as_deref() == Some("Swap to white PLA")
        )));
        assert!(
            workflow
                .operations
                .iter()
                .any(|op| matches!(op, Operation::ClearLayerPauses))
        );
        assert!(workflow.operations.iter().any(|op| matches!(
            op,
            Operation::SetFilamentCostPerKg(Some(v)) if (*v - 24.50).abs() < 1e-9
        )));

        // Wave 7 CLI parity: custom start/end G-code authoring and clearing.
        let wave7 = parse_args(&[
            "open",
            "part.spil",
            "--start-gcode",
            "M117 Spiling\\nG4 P500",
            "--end-gcode",
            "M300 S440 P200",
            "--clear-custom-gcode",
        ])
        .unwrap()
        .unwrap();
        let Command::Project { workflow, .. } = wave7.command else {
            panic!("project expected");
        };
        assert!(workflow.operations.iter().any(|op| matches!(
            op,
            Operation::SetCustomStartGcode(text) if text == "M117 Spiling\nG4 P500"
        )));
        assert!(workflow.operations.iter().any(|op| matches!(
            op,
            Operation::SetCustomEndGcode(text) if text == "M300 S440 P200"
        )));
        assert!(
            workflow
                .operations
                .iter()
                .any(|op| matches!(op, Operation::ClearCustomGcode))
        );

        // Reject malformed goals, load axes, face rules, layer pauses, missing Bambu serial, and non-LAN public IPs.
        for bad in [
            &["edit", "p.spil", "--orient-goal", "1:invalid"][..],
            &["edit", "p.spil", "--load-axis", "1,2"][..],
            &["edit", "p.spil", "--face-rule", "bad-spec"][..],
            &["open", "p.spil", "--pause-at-layer", "0"][..],
            &["open", "p.spil", "--pause-at-layer", "3:bad;comment"][..],
            &["open", "p.spil", "--start-gcode", "M117 café"][..],
            &["open", "p.spil", "--filament-cost-per-kg", "-5"][..],
            &["open", "p.spil", "--send-bambu-lan", "192.168.1.60"][..],
            &["open", "p.spil", "--send-moonraker", "8.8.8.8:7125"][..],
        ] {
            assert!(
                parse_args(bad).is_err(),
                "expected CLI rejection for {bad:?}"
            );
        }
    }
}
