// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

mod color;
mod geometry;
mod library;
mod project;
use spiling_contracts::{geometry::PlaneMm, metadata, operation_view, rpc::RunDiagnosticRequest};
use spiling_engine_client::{EngineClient, export as output};
use std::{env, ffi::OsString, io::Write, path::PathBuf, process::ExitCode, time::Instant};
use uuid::Uuid;
type Error = Box<dyn std::error::Error>;
const USAGE: &str = "usage: spiling-cli [--engine PATH] [--store PATH] diagnose | triangle [--output FILE] | job [--request-id UUID] [--chunks N] [--delay-ms N] [--chunk-bytes N] [--input-revision TEXT]\n       spiling-cli geometry (--scene SCENE_JSON | --source PATH...) [--section ox,oy,oz:nx,ny,nz] [--out DIRECTORY] [--engine PATH]\n       spiling-cli project (create|edit|save|open|inspect|recover) PROJECT.spil [--import MODEL] [--reload DEF_ID MODEL] [--reload-preview DEF_ID MODEL] [--confirm-ambiguous] [--add DEFINITION_ID POSE_JSON] [--pose OCCURRENCE_ID POSE_JSON] [--remove ID] [--surface-finish OCC FACE SCOPE FINISH_JSON] [--surface-image OCC FACE SCOPE IMAGE_PATH PARAMETERS_JSON] [--surface-image-out HASH NEW_FILE] [--remove-surface-finish LAYER_ID] [--surface-finish-enabled LAYER_ID true|false] [--face-rule OCC FACE KIND [VALUE]] [--clear-face-rules [OCC]] [--wall-order inner-first|outer-first|inner-outer-inner] [--scarf-seam off|smooth] [--ironing on|off] [--monotonic-top on|off] [--one-wall-top on|off] [--uniform-sheen on|off] [--elephant-foot MM] [--hole-comp MM] [--xy-scale FACTOR] [--z-scale FACTOR] [--avoid-crossing-walls on|off] [--brim off|auto|narrow|always] [--skirt on|off] [--process-set OCC SCOPE FRACTION] [--process-set-box OCC SCOPE MIN_X MIN_Y MIN_Z MAX_X MAX_Y MAX_Z FRACTION none|separator-wall|horizontal-diaphragm:MM] [--process-reset OCC SCOPE] [--process-edit EDIT_JSON] [--process-resolve OCC] [--undo] [--redo] [--printer SETUP_OR_NAME] [--material FAMILY_OR_FILAMENT] [--quality draft|standard|fine] [--priority balanced|fast|surface|precision|strength] [--supports on|off] [--support-build-plate-only] [--support-overhang-angle DEG] [--support-interface-material FAMILY_OR_FILAMENT] [--ams-slot OCC:SLOT] [--list-printers] [--list-materials] [--intent JSON_FILE] [--material-profile JSON_FILE] [--tool-profile TOOL_ID JSON_FILE] [--material-catalog JSON_FILE] [--material-search QUERY] [--material-page OFFSET] [--material-select PROFILE_ID REVISION] [--material-inspect] [--place-on-bed OCC] [--center-on-bed OCC] [--auto-orient OCC] [--lay-flat-face OCC:FACE] [--propose-orientations OCC] [--orient-goal OCC:GOAL] [--load-axis X,Y,Z] [--repair-mesh] [--place-all-on-bed] [--center-all-on-bed] [--auto-orient-all] [--layout-style balanced|dense] [--arrange | --make-copies OCC QUANTITY | --make-copies-across-plates OCC QUANTITY | --fill-plate OCC LIMIT | --layout REQUEST_JSON] [--apply-layout] [--plate INDEX_OR_UUID] [--plate-create NAME] [--plate-rename NAME] [--plate-duplicate NAME] [--plate-move TARGET OCC] [--plate-copy TARGET OCC] [--plate-remove] [--plate-edit JSON_FILE] [--preflight] [--compile] [--verify] [--manufacturing-out NEW_DIRECTORY] [--replay-out NEW_FILE] [--send-moonraker [http(s)://]HOST[:PORT]] [--send-prusalink [http(s)://]HOST[:PORT]] [--prusalink-storage usb|local] [--send-octoprint [http(s)://]HOST[:PORT]] [--api-key KEY|env:VAR] [--send-bambu-lan HOST:SERIAL] [--access-code CODE|env:VAR] [--ftps-port PORT] [--mqtt-port PORT] [--send-filename NAME] [--send-timeout SEC] [--start-print] [--stock-match QUERY_JSON] [--stock-keep-recipe INDEX NAME] [--stock-keep-filament INDEX] [--stock-study] [--project-recipes] [--recipe-import TRANSFER_JSON] [--recipe-use RECIPE_UUID] [--recipe-inspect RECIPE_UUID] [--recipe-study RECIPE_UUID CONTEXT_JSON] [--recipe-capture NAME INGREDIENTS_JSON] [--recipe-save RECIPE_UUID] [--save] [--save-as NEW_PROJECT.spil] [--read-only] [--inspect-face OCC FACE] [--section PLANE] [--out NEW_DIRECTORY] [--engine PATH]\n       spiling-cli project --list-printers | --list-materials\n       spiling-cli color HEX... [--mode exact|nearest|descriptive] [--engine PATH]\nProjects are regular SQLite .spil files, not directories. Existing development project directories are unsupported and must be recreated from original inputs. Create and Save As require a new file; no target is overwritten and no suffix is silently appended. --store is a separate operations ledger, never project storage. Project operations execute in flag order. Surface and process scope is definition or occurrence. --process-set updates the authoritative scoped WholeOwnedVolume SparseFraction replacement with 0 < fraction <= 1, allocating a contribution only when absent; it changes sparse spacing, not global printer/recipe permissions. --process-set-box authors a physical mask in definition-local millimetres: all six bounds must be finite with MIN < MAX on each axis (min inclusive, max exclusive). It updates the existing exact-scope box operation, including changed bounds, or allocates once. The final permission argument is required: none persists unauthorized intent (Compile blocks nonempty joins); separator-wall explicitly permits a permanent separator of the current recipe bead width, not a removable support or strength guarantee; horizontal-diaphragm:MM explicitly permits a permanent horizontal diaphragm plate of the given finite strictly positive thickness in millimetres. --process-reset clears all layers, including boxes, in that exact scope to inherit the definition/recipe value. --process-edit accepts bounded typed ProcessEdit JSON for explicit layer/operation replace, erase, enable, remove and reorder. Erase clears that layer's contribution, not inherited values. --process-resolve is read-only and captures the engine's base whole-owned value, inherited value, global fraction and responsible layer/operation IDs; box masks are excluded from those values and are preserved in project.process_document. project.resolved_process exposes current authoritative whole-owned resolutions when intent exists. Any process edit invalidates active manufacturing artifacts. Finish JSON is smooth, vertical_ribs, cylindrical_ribs or a checked current image_relief reference. --surface-image imports bounded PNG/PGM through the engine with explicit depth_mm, u_repeats, u_phase_fraction, z_period_mm, z_phase_mm, edge_margin_mm and vertical_error_mm. Image U wraps periodically; image top faces positive source Z; mapping is source-relative, not native seam/UV or world-layer indexed. --surface-image-out retrieves canonical PGM through a fresh revision-bound read-only operation. Surface assignment validates the current native face; compilation requires certified full-height exterior rectangular walls or complete vertical cylinders and checked process/pose/resource admission. STL import defaults to millimetres; --import-units mm|cm|um|m|inch|ft and --source-plate N apply to the next --import. STEP/3MF declared units remain authoritative. Bed preparation requires explicit full intent and admitted source bounds. --preflight is input eligibility, not native slicing or physical qualification. --replay-out on create/inspect requests fresh actual-program motion. Inspect is inherently read-only; --read-only switches an otherwise writable project mode. --printer selects a shipped setup by id, label or words (or a configured My hardware machine by nickname) as project hardware; --material creates the complete default intent from it through the engine (a generic family such as pla/petg/abs/asa/tpu/pa/pa_cf/pc/pva/hips/petg_cf, or a project filament by name or id), with --quality (default standard) and --supports (default: the printer's automatic supports where it declares them, otherwise off, as in the workbench). Unknown or ambiguous names are errors listing the candidates; the report records each resolution and every value created. Ordered --infill rectilinear|grid|gyroid|cross-hatch|lightning|cathedral and --infill-percent 0..100 update an existing --material/--intent selection before --compile; density is nominal and actual material is reported. --intent reads bounded inert JSON, not executable TypeScript.";

struct Options {
    command: Command,
    engine: PathBuf,
    store: Option<PathBuf>,
}
const STORAGE_USAGE: &str = "Storage maintenance: project open FILE.spil --storage-stats | --collect-unreachable | --compact-to NEW.spil. Stats permits read-only inspect. Collection retains current and previous roots; compact exclusively creates a new project file without switching the open attachment. Maintenance does not change project history or scene. Interrupted scratch and uncertain publication require explicit inspection, never automatic retry.";
const ANALYSIS_USAGE: &str = "Analyze (ordered): --analysis-case NAME OCC basic|enhanced creates a source-bound draft or changes the named case's mode on the selected plate. --analysis-load NAME FACE FX FY FZ MX MY MZ sets a finite whole-source-face load: N and N.mm, source-local axes, total moment about the source origin. --analysis-contact NAME FACE CX CY CZ DIAMETER FX FY FZ prepares a native clipped disk with source-local mm/N, computing its lever-arm moment and preserving total force. --analysis-fix NAME FACE fixes XYZ translation over another whole face. --analysis-edit EDIT_JSON supports typed put/remove and directional restraints. Names are unique per plate; no force or lever arm is inferred. project.analysis returns saved case intent in inspect/read-only mode. --analysis-run NAME SETTINGS_JSON_FILE requests the native CPU FP64 assumed-law whole-part macro study and returns computed field samples plus an operation artifact; it requires an explicitly compatible recipe/law hypothesis and permits read-only inspection. --analysis-return OPERATION_NAME retrieves a historical completed result without solving. Use --store DIRECTORY on both invocations to retain artifacts across CLI exit; the default CLI store is temporary. --analysis-run-and-attach NAME SETTINGS_JSON_FILE explicitly runs and attaches through the revision-checked engine writer; save publishes the captured fields/assumptions in portable .spil. --analysis-attach INPUT_HASH exposes adoption separately within a live invocation. --analysis-saved NAME reads attached fields without solving using only .spil and a fresh temporary store, including read-only inspection. Attached results do not depend on the old ledger. Numerical costs describe the original calculation, not retrieval. Coverage is bounded, accuracy/calibration remain unqualified, and this is not the shipped Basic release. No strength or breaking-load claim. Both modes are FDM-specialized; reference is not a third mode. See docs/protocol/analysis.md.";
const FASTENER_USAGE: &str = "Attach fastener (ordered): --analysis-clamp NAME FACE start|end WASHER_DIAMETER_MM grounds six distributed motions over a native washer annulus. --analysis-pin NAME FACE free|fixed free|fixed declares axial-slide then spin freedoms on the complete bore. --analysis-engagement NAME FACE start|end DEPTH_MM declares ideal bonded engagement, not detected/calibrated threads. --analysis-unfasten NAME ID removes a connection. Prepare native bore ownership through the same service as the workbench. Fastener failure is excluded; printed material still deforms and carries stress. Free pin mechanisms refuse without hidden restraints. Current execution is a single-through-hole rectangular-plate assumed-law CPU study; Enhanced and general threaded geometry refuse.";
const ALTERNATIVE_USAGE: &str = "Try and Compare: --evaluate INTENT_JSON and --compare-option ID compile and independently replay a transient alternative without changing Current; read-only inspection is supported. --options lists retained names; --get-option ID retrieves exact input. --keep-option NAME retains only the latest successful current-revision evaluation; --remove-option ID removes it; --apply-option ID explicitly adopts its intent and invalidates Current output. Retained options keep their original source context and refuse after incompatible context edits. Ordinary --manufacturing-out and --replay-out always inspect Current, never alternatives. Material and segment counts describe actual replay; duration is undefined, not estimated.";
enum Command {
    Diagnose,
    Library(library::Workflow),
    Color(spiling_contracts::color_naming::ColorNamingRequest),
    Job {
        request: RunDiagnosticRequest,
    },
    Triangle {
        output: Option<PathBuf>,
    },
    Geometry {
        input: geometry::SceneInput,
        plane: Option<PlaneMm>,
        output: Option<PathBuf>,
    },
    Project {
        workflow: project::Workflow,
        plane: Option<PlaneMm>,
        output: Option<PathBuf>,
        manufacturing_output: Option<PathBuf>,
        replay_output: Option<PathBuf>,
        surface_image_output: Option<PathBuf>,
        appearance_report_output: Option<PathBuf>,
        optical_report_output: Option<PathBuf>,
    },
}
fn set_once<T>(target: &mut Option<T>, value: T, name: &str) -> Result<(), Error> {
    if target.replace(value).is_some() {
        return Err(format!("duplicate {name}").into());
    }
    Ok(())
}
fn parse_options(args: impl IntoIterator<Item = OsString>) -> Result<Option<Options>, Error> {
    let mut args = args.into_iter();
    let mut command = None;
    let mut engine = None;
    let mut store = None;
    let mut request = RunDiagnosticRequest {
        parent: "diagnostics/default".into(),
        request_id: Uuid::new_v4().to_string(),
        chunk_count: 4,
        delay_ms: 250,
        chunk_bytes: 64,
        input_revision: "diagnostic".into(),
    };
    let mut job_flags = false;
    let mut triangle_output = None;
    let mut output = None;
    let mut recipe = None;
    let mut sources = Vec::new();
    let mut plane = None;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--help" | "-h") => return Ok(None),
            Some("--engine") => set_once(
                &mut engine,
                PathBuf::from(args.next().ok_or("--engine requires a path")?),
                "--engine",
            )?,
            Some("--store") => set_once(
                &mut store,
                PathBuf::from(args.next().ok_or("--store requires a path")?),
                "--store",
            )?,
            Some(
                flag @ ("--request-id" | "--chunks" | "--delay-ms" | "--chunk-bytes"
                | "--input-revision"),
            ) => {
                job_flags = true;
                let value = args.next().ok_or("missing job option value")?;
                let value = value.to_str().ok_or("job options must be UTF-8")?;
                match flag {
                    "--request-id" => {
                        Uuid::parse_str(value)?;
                        request.request_id = value.into();
                    }
                    "--chunks" => request.chunk_count = value.parse()?,
                    "--delay-ms" => request.delay_ms = value.parse()?,
                    "--chunk-bytes" => request.chunk_bytes = value.parse()?,
                    "--input-revision" => request.input_revision = value.into(),
                    _ => unreachable!(),
                }
            }
            Some("--output") => set_once(
                &mut triangle_output,
                PathBuf::from(args.next().ok_or("--output requires a path")?),
                "--output",
            )?,
            Some("--out") => set_once(
                &mut output,
                PathBuf::from(args.next().ok_or("--out requires a path")?),
                "--out",
            )?,
            Some("--scene") => set_once(
                &mut recipe,
                PathBuf::from(args.next().ok_or("--scene requires a path")?),
                "--scene",
            )?,
            Some("--source") => sources.push(PathBuf::from(
                args.next().ok_or("--source requires a native path")?,
            )),
            Some("--section") => set_once(
                &mut plane,
                geometry::parse_plane(
                    args.next()
                        .ok_or("--section requires a plane")?
                        .to_str()
                        .ok_or("section must be UTF-8")?,
                )?,
                "--section",
            )?,
            Some("library") if command.is_none() => return library::parse(args, engine, store),
            Some("color") if command.is_none() => {
                if triangle_output.is_some()
                    || output.is_some()
                    || recipe.is_some()
                    || !sources.is_empty()
                    || plane.is_some()
                    || job_flags
                {
                    return Err("geometry/triangle/job flags cannot precede color".into());
                }
                return color::parse(args, engine, store);
            }
            Some("project") if command.is_none() => {
                if triangle_output.is_some()
                    || output.is_some()
                    || recipe.is_some()
                    || !sources.is_empty()
                    || plane.is_some()
                    || job_flags
                {
                    return Err("geometry/triangle flags cannot precede project".into());
                }
                return project::parse(args, engine, store);
            }
            Some("diagnose" | "triangle" | "job" | "geometry") if command.is_none() => {
                command = arg.to_str().map(str::to_owned)
            }
            _ => return Err(format!("unrecognized argument {arg:?}; {USAGE}").into()),
        }
    }
    let command = command.ok_or(USAGE)?;
    if command != "job" && job_flags {
        return Err("diagnostic job flags are only valid with job".into());
    }
    if command != "geometry"
        && (output.is_some() || recipe.is_some() || !sources.is_empty() || plane.is_some())
    {
        return Err("--scene, --source, --section and --out are only valid with geometry".into());
    }
    if command != "triangle" && triangle_output.is_some() {
        return Err("--output is only valid with triangle".into());
    }
    let command = match command.as_str() {
        "diagnose" => Command::Diagnose,
        "job" => Command::Job { request },
        "triangle" => Command::Triangle {
            output: triangle_output,
        },
        "geometry" => Command::Geometry {
            input: geometry::SceneInput::load(recipe.as_deref(), &sources)?,
            plane,
            output,
        },
        _ => unreachable!(),
    };
    let engine = engine.unwrap_or(
        env::current_exe()?.with_file_name(format!("spiling-engine{}", env::consts::EXE_SUFFIX)),
    );
    Ok(Some(Options {
        command,
        engine,
        store,
    }))
}

async fn run(options: Options) -> Result<(), Error> {
    // Input validation and exclusive output admission occur before spawning.
    let mut output = match &options.command {
        Command::Geometry {
            output: Some(path), ..
        }
        | Command::Project {
            output: Some(path), ..
        } => Some(output::OutputDirectory::create(path)?),
        _ => None,
    };
    let mut manufacturing_output = match &options.command {
        Command::Project {
            manufacturing_output: Some(path),
            ..
        } => Some(output::OutputDirectory::create(path)?),
        _ => None,
    };
    let mut replay_output = match &options.command {
        Command::Project {
            replay_output: Some(path),
            ..
        } => Some(output::OutputFile::create(path)?),
        _ => None,
    };
    let mut surface_image_output = match &options.command {
        Command::Project {
            surface_image_output: Some(path),
            ..
        } => Some(output::OutputFile::create(path)?),
        _ => None,
    };
    let mut appearance_report_output = match &options.command {
        Command::Project {
            appearance_report_output: Some(path),
            ..
        } => Some(output::OutputFile::create(path)?),
        _ => None,
    };
    let mut optical_report_output = match &options.command {
        Command::Project {
            optical_report_output: Some(path),
            ..
        } => Some(output::OutputFile::create(path)?),
        _ => None,
    };
    let start = Instant::now();
    let mut client = if let Some(store) = &options.store {
        EngineClient::spawn_in(&options.engine, store).await?
    } else {
        EngineClient::spawn(&options.engine).await?
    };
    let handshake_us = start.elapsed().as_micros();
    let operation: Result<serde_json::Value, Error> = async {
        let transfer = Instant::now();
        let mut report = match options.command {
            Command::Library(workflow) => library::execute(&client.rpc(), workflow).await?,
            Command::Color(request) => {
                serde_json::json!({"command":"color","hello":client.hello(),"naming":client.rpc().name_colors(&request).await?})
            },
            Command::Diagnose => {
                client.ping().await?;
                serde_json::json!({"command": "diagnose", "engine": options.engine.to_string_lossy(), "hello": client.hello(), "ping": "pong", "ping_us": transfer.elapsed().as_micros()})
            },
            Command::Job { request } => {
                let rpc = client.rpc();
                let accepted = rpc.run_diagnostic(request).await?;
                let mut watch = rpc.watch_operation(accepted.name).await?;
                let mut fetched = 0;
                let mut bytes = 0;
                let mut partial_updates = 0;
                let mut completed = None;
                while let Some(op) = watch.message().await? {
                    let view = operation_view(&op).map_err(std::io::Error::other)?;
                    eprintln!("{}", serde_json::json!({"event":"operation_progress","operation":view}));
                    let meta = metadata(&op).map_err(std::io::Error::other)?;
                    for artifact in meta.outputs.iter().skip(fetched) {
                        bytes += rpc.read_artifact(artifact).await?.len();
                    }
                    fetched = meta.outputs.len();
                    if !op.done && fetched > 0 { partial_updates += 1; }
                    if op.done {
                        if let Some(message) = &view.error_message { return Err(message.clone().into()); }
                        completed = Some(serde_json::json!({"command":"job","operation":view,"bytes":bytes,"partial_updates":partial_updates}));
                        break;
                    }
                }
                completed.ok_or("operation watch ended without terminal result")?
            },
            Command::Triangle { output } => {
                let payload = client.triangle().await?;
                let transfer_us = transfer.elapsed().as_micros();
                if let Some(path) = &output { std::fs::write(path, &payload)?; }
                serde_json::json!({"command": "triangle", "synthetic": true, "bytes": payload.len(), "transfer_us": transfer_us, "output": output.as_ref().map(|path| path.to_string_lossy()), "pid": client.hello().pid})
            },
            Command::Geometry { input, plane, output: output_path } => {
                let mut report = geometry::run(&mut client, input, plane, output.as_mut()).await?;
                report["transfer_and_jobs_us"] = serde_json::json!(transfer.elapsed().as_micros());
                report["output"] = serde_json::json!(output_path.as_ref().map(|path| path.to_string_lossy()));
                report
            },
            Command::Project { workflow, plane, output: output_path, manufacturing_output: manufacturing_path, replay_output: replay_path, surface_image_output: image_path, appearance_report_output: appearance_path, optical_report_output: optical_path } => {
                let mut report = Box::pin(project::run(&mut client, workflow, plane, project::Outputs {
                    geometry: output.as_mut(),
                    manufacturing: manufacturing_output.as_mut(),
                    replay: replay_output.as_mut(),
                    surface_image: surface_image_output.as_mut(),
                    appearance_report: appearance_report_output.as_mut(),
                    optical_report: optical_report_output.as_mut(),
                })).await?;
                report["transfer_and_jobs_us"] = serde_json::json!(transfer.elapsed().as_micros());
                report["output"] = serde_json::json!(output_path.as_ref().map(|path| path.to_string_lossy()));
                report["manufacturing_output"] = serde_json::json!(manufacturing_path.as_ref().map(|path| path.to_string_lossy()));
                report["replay_output"] = serde_json::json!(replay_path.as_ref().map(|path| path.to_string_lossy()));
                report["surface_image_output"] = serde_json::json!(image_path.as_ref().map(|path| path.to_string_lossy()));
                report["appearance_report_output"] = serde_json::json!(appearance_path.as_ref().map(|path| path.to_string_lossy()));
                report["optical_report_output"] = serde_json::json!(optical_path.as_ref().map(|path| path.to_string_lossy()));
                report
            },
        };
        report["handshake_us"] = serde_json::json!(handshake_us);
        Ok(report)
    }.await;
    let report = match operation {
        Ok(report) => report,
        Err(error) => {
            let _ = client.terminate().await;
            return Err(error);
        }
    };
    // A completion manifest must never certify a failed shutdown. Child cleanup
    // remains explicit for every failure after spawn, including output failure.
    if let Err(error) = client.shutdown().await {
        let _ = client.terminate().await;
        return Err(error.into());
    }
    if let Some(output) = &mut output {
        output.write("manifest.json", &serde_json::to_vec_pretty(&report)?)?;
    }
    if let Some(output) = &mut manufacturing_output {
        output.write("manifest.json", &serde_json::to_vec_pretty(&report)?)?;
    }
    // Observe stdout errors rather than panicking with an abandoned transaction.
    let mut stdout = std::io::stdout().lock();
    serde_json::to_writer(&mut stdout, &report)?;
    stdout.write_all(b"\n")?;
    stdout.flush()?;
    if let Some(output) = &mut output {
        output.commit();
    }
    if let Some(output) = &mut manufacturing_output {
        output.commit();
    }
    if let Some(output) = &mut replay_output {
        output.commit();
    }
    if let Some(output) = &mut surface_image_output {
        output.commit();
    }
    if let Some(output) = &mut appearance_report_output {
        output.commit();
    }
    if let Some(output) = &mut optical_report_output {
        output.commit();
    }
    Ok(())
}

fn failure_report(error: &(dyn std::error::Error + 'static)) -> serde_json::Value {
    use spiling_engine_client::ClientError;
    if let Some(failure) = error.downcast_ref::<project::BuildEnvelopeExceeded>() {
        return serde_json::json!({
            "level": "error", "event": "cli_failure", "domain": "placement",
            "error": {
                "code": "build_envelope_exceeded", "message": failure.to_string(),
                "placed_bounds_mm": failure.placed_bounds_mm,
                "build_envelope": failure.build_envelope,
            }
        });
    }
    if let Some(failure) = error.downcast_ref::<project::SaveFailure>() {
        let mut report = failure_report(failure.error.as_ref());
        report["project"] = serde_json::json!(failure.project);
        report["operation"] = serde_json::json!("save");
        return report;
    }
    if let Some(failure) = error.downcast_ref::<project::ManufacturingFailure>() {
        let mut report = failure_report(failure.error.as_ref());
        report["project"] = serde_json::json!(failure.project);
        report["manufacturing"] = failure.manufacturing.clone();
        return report;
    }
    match error.downcast_ref::<ClientError>() {
        Some(ClientError::Project(error)) => {
            serde_json::json!({"level":"error","event":"cli_failure","domain":"project","error":error,"message":error.to_string()})
        }
        Some(ClientError::Library(error)) => {
            serde_json::json!({"level":"error","event":"cli_failure","domain":"library","code":error.code,"message":error.message})
        }
        Some(ClientError::Geometry(error)) => {
            serde_json::json!({"level":"error","event":"cli_failure","domain":"geometry","error":error,"message":error.to_string()})
        }
        Some(ClientError::Manufacturing(error)) => {
            serde_json::json!({"level":"error","event":"cli_failure","domain":"manufacturing","error":error,"message":error.to_string(),"software_only":true,"not_machine_ready":true})
        }
        Some(error) => {
            serde_json::json!({"level":"error","event":"cli_failure","domain":"transport","fatal":error.is_fatal(),"message":error.to_string()})
        }
        None => {
            serde_json::json!({"level":"error","event":"cli_failure","domain":"input_or_output","message":error.to_string()})
        }
    }
}

#[tokio::main(worker_threads = 2)]
async fn main() -> ExitCode {
    let result = match parse_options(env::args_os().skip(1)) {
        Ok(Some(options)) => run(options).await,
        Ok(None) => {
            println!(
                "{USAGE}\n\n{STORAGE_USAGE}\n\n{ANALYSIS_USAGE}\n\n{FASTENER_USAGE}\n\n{ALTERNATIVE_USAGE}\n{}",
                library::USAGE
            );
            println!(
                "Read-only manufacturing: adjacent --verify --manufacturing-out NEW_DIRECTORY share one fresh independent replay. Standalone or separate --verify requests still replay independently."
            );
            println!(
                "Portable hardware (ordered): project --library ABSOLUTE.spil --hardware-local MACHINE_UUID PLATE_UUID FACE | --hardware CAPTURE_JSON | --hardware-clear. The project captures public planning definitions; physical names and remembered device selections stay in My library. Direct opt-in private LAN delivery supports Klipper/Moonraker (--send-moonraker), PrusaLink (--send-prusalink), OctoPrint (--send-octoprint), and Bambu Lab LAN (--send-bambu-lan); transfers verify freshly and never replay on restart."
            );
            println!(
                "Portable materials: project --library ABSOLUTE.spil --library-use FILAMENT_UUID --project-materials --project-material-profile FILAMENT_UUID PROFILE_ID REVISION SETUP_JSON"
            );
            println!(
                "Appearance study flags (ordered; no geometry required): --appearance-palette NATIVE_JSON_PATH --appearance-target TARGET_JSON_FILE --appearance-limits LIMITS_JSON_FILE --appearance-compare --appearance-accept KEY --appearance-accept-report --appearance-report NEW_FILE. Compare/report permit read-only; acceptance requires the latest complete current-revision comparison. Target and limits are bounded inert JSON; reports are fetched from the engine, not evaluated locally."
            );
            println!(
                "Optical reference studies (ordered, software-only): --optical-study REQUEST_JSON --optical-compare --optical-accept requested|best|INDEX --optical-accept-report --optical-report NEW_FILE. Compare/report permit read-only; explicit complete acceptance is revision-bound. Prusa v7 estimates are not calibrated Spiling color or routed printing."
            );
            Ok(())
        }
        Err(error) => Err(error),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{}", failure_report(error.as_ref()));
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn placement_refusal_retains_typed_bounds_without_matching_prose() {
        use spiling_contracts::geometry::AabbMm;
        let failure = project::BuildEnvelopeExceeded {
            placed_bounds_mm: AabbMm::new([-5.0, 0.0, 0.0], [25.0, 10.0, 8.0]).unwrap(),
            build_envelope: AabbMm::new([0.0; 3], [20.0; 3]).unwrap(),
        };
        let report = failure_report(&failure);
        assert_eq!(report["error"]["code"], "build_envelope_exceeded");
        assert_eq!(report["error"]["placed_bounds_mm"]["min"][0], -5.0);
        assert_eq!(report["error"]["build_envelope"]["max"][0], 20.0);
    }
    fn parse(args: &[&str]) -> Result<Option<Options>, Error> {
        parse_options(args.iter().map(OsString::from))
    }
    #[test]
    fn geometry_arguments_fail_before_engine_start() {
        for args in [
            vec!["geometry"],
            vec![
                "geometry",
                "--source",
                "part.step",
                "--scene",
                "recipe.json",
            ],
            vec![
                "geometry",
                "--source",
                "part.step",
                "--section",
                "0,0,0:0,0,0",
            ],
            vec!["geometry", "--source", "part.step", "--output", "x"],
            vec!["diagnose", "--out", "x"],
            vec![
                "geometry",
                "--source",
                "part.step",
                "--engine",
                "x",
                "--engine",
                "y",
            ],
        ] {
            assert!(parse(&args).is_err(), "{args:?}");
        }
    }
    #[test]
    fn repeated_sources_and_explicit_diagnostics_remain_distinct() {
        let options = parse(&[
            "geometry",
            "--source",
            "one.step",
            "--source",
            "two.step",
            "--section",
            "0,0,4:0,0,1",
        ])
        .unwrap()
        .unwrap();
        assert!(matches!(options.command, Command::Geometry { .. }));
        assert!(options.store.is_none());
        assert!(matches!(
            parse(&["triangle", "--output", "triangle.bin"])
                .unwrap()
                .unwrap()
                .command,
            Command::Triangle { .. }
        ));
    }
    #[cfg(unix)]
    #[test]
    fn preserves_non_utf8_native_source_arguments() {
        use std::os::unix::ffi::OsStringExt;
        let source = OsString::from_vec(b"part-\xff.step".to_vec());
        assert!(
            parse_options([
                OsString::from("geometry"),
                OsString::from("--source"),
                source
            ])
            .is_ok()
        );
    }
}
