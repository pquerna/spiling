// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

//! Checked typed manufacturing RPC adapters. Bundle JSON remains a persistence format.
use crate::{
    geometry::{DefinitionId, OccurrenceId, SourceHash},
    manufacturing::*,
    project::{PrintLayoutId, ProjectRevision},
    rpc,
};
use std::sync::Arc;

fn required<T>(value: Option<T>, field: &str) -> Result<T, String> {
    value.ok_or_else(|| format!("missing {field}"))
}
fn valid<T>(
    value: T,
    check: impl FnOnce(&T) -> Result<(), ManufacturingError>,
) -> Result<T, String> {
    check(&value).map_err(|e| e.to_string())?;
    Ok(value)
}

#[derive(Debug, Clone)]
pub enum ManufacturingCall {
    Execute(rpc::ManufacturingRequest),
    Compile(rpc::CompileManufacturingRequest),
    EvaluateAlternative(rpc::EvaluateManufacturingAlternativeRequest),
    Preflight(rpc::PreflightManufacturingRequest),
    Verify(rpc::VerifyManufacturingRequest),
}

pub fn manufacturing_call(
    command: ManufacturingCommand,
    request_id: &str,
) -> Result<ManufacturingCall, String> {
    super::request_id(request_id)?;
    match command {
        command @ (ManufacturingCommand::EvaluateAlternative { .. }
        | ManufacturingCommand::EvaluateInteriorPolicy { .. }) => {
            let mut request = rpc::EvaluateManufacturingAlternativeRequest::try_from(command)?;
            request.request_id = request_id.to_owned();
            Ok(ManufacturingCall::EvaluateAlternative(request))
        }
        command @ ManufacturingCommand::Preflight { .. } => {
            let mut request = rpc::PreflightManufacturingRequest::try_from(command)?;
            request.request_id = request_id.to_owned();
            Ok(ManufacturingCall::Preflight(request))
        }
        command @ ManufacturingCommand::Compile { .. } => {
            let mut request = rpc::CompileManufacturingRequest::try_from(command)?;
            request.request_id = request_id.to_owned();
            Ok(ManufacturingCall::Compile(request))
        }
        command @ ManufacturingCommand::Inspect { .. } => {
            let mut request = rpc::VerifyManufacturingRequest::try_from(command)?;
            request.request_id = request_id.to_owned();
            Ok(ManufacturingCall::Verify(request))
        }
        command => Ok(ManufacturingCall::Execute(command.try_into()?)),
    }
}

impl TryFrom<ManufacturingCommand> for rpc::ManufacturingRequest {
    type Error = String;
    fn try_from(value: ManufacturingCommand) -> Result<Self, String> {
        use rpc::manufacturing_request::Command;
        let layout_id = value.layout_id().as_str().to_owned();
        let (session_id, command) = match value {
            ManufacturingCommand::Get { session_id, .. } => {
                (session_id, Command::Get(rpc::GetManufacturingRequest {}))
            }
            ManufacturingCommand::SetIntent {
                layout_id: _,
                session_id,
                base_revision,
                intent,
            } => (
                session_id,
                Command::SetIntent(rpc::SetManufacturingIntentRequest {
                    base_revision: base_revision.get(),
                    intent: Some(Arc::unwrap_or_clone(intent).try_into()?),
                }),
            ),
            ManufacturingCommand::EditInteriorPolicy {
                session_id,
                base_revision,
                edit,
                ..
            } => (
                session_id,
                Command::EditInteriorPolicy(rpc::EditInteriorPolicyRequest {
                    base_revision: base_revision.get(),
                    edit: Some(edit.try_into()?),
                }),
            ),
            ManufacturingCommand::ReviewMaterials {
                layout_id: _,
                session_id,
                base_revision,
                request,
            } => (
                session_id,
                Command::ReviewMaterials(rpc::ReviewMaterialsRequest {
                    base_revision: base_revision.get(),
                    request: Some(request.try_into()?),
                }),
            ),
            ManufacturingCommand::ApplyMaterialProfile {
                tool_id,
                layout_id: _,
                session_id,
                base_revision,
                selection,
            } => {
                if let Some(id) = &tool_id {
                    routing_label(id)?;
                }
                (
                    session_id,
                    Command::ApplyMaterialProfile(rpc::ApplyMaterialProfileRequest {
                        tool_id,
                        base_revision: base_revision.get(),
                        selection: Some(selection.try_into()?),
                    }),
                )
            }
            ManufacturingCommand::CreateDefaultIntent {
                layout_id: _,
                session_id,
                base_revision,
                request,
            } => {
                request.validate().map_err(|e| e.message)?;
                (
                    session_id,
                    Command::CreateDefaultIntent(default_intent_to_rpc(base_revision, request)?),
                )
            }
            _ => return Err("long manufacturing command requires its dedicated RPC".into()),
        };
        let parent = format!("sessions/{}", session_id.as_str());
        super::session_parent(&parent)?;
        Ok(Self {
            layout_id,
            parent,
            command: Some(command),
        })
    }
}
impl TryFrom<rpc::ManufacturingRequest> for ManufacturingCommand {
    type Error = String;
    fn try_from(value: rpc::ManufacturingRequest) -> Result<Self, String> {
        use rpc::manufacturing_request::Command;
        let session_id = super::session_parent(&value.parent)?;
        let layout_id = PrintLayoutId::parse(value.layout_id).map_err(|e| e.to_string())?;
        match required(value.command, "manufacturing command")? {
            Command::Get(_) => Ok(Self::Get {
                session_id,
                layout_id,
            }),
            Command::EditInteriorPolicy(request) => Ok(Self::EditInteriorPolicy {
                layout_id,
                session_id,
                base_revision: ProjectRevision(request.base_revision),
                edit: required(request.edit, "interior policy edit")?.try_into()?,
            }),
            Command::ReviewMaterials(request) => Ok(Self::ReviewMaterials {
                layout_id,
                session_id,
                base_revision: ProjectRevision(request.base_revision),
                request: required(request.request, "material review request")?.try_into()?,
            }),
            Command::ApplyMaterialProfile(request) => {
                if let Some(id) = &request.tool_id {
                    routing_label(id)?;
                }
                Ok(Self::ApplyMaterialProfile {
                    tool_id: request.tool_id,
                    layout_id,
                    session_id,
                    base_revision: ProjectRevision(request.base_revision),
                    selection: required(request.selection, "material profile selection")?
                        .try_into()?,
                })
            }
            Command::CreateDefaultIntent(request) => Ok(Self::CreateDefaultIntent {
                layout_id,
                session_id,
                base_revision: ProjectRevision(request.base_revision),
                request: default_intent_from_rpc(request)?,
            }),
            Command::Staged(_) => Err("staged manufacturing request was not resolved".into()),
            Command::SetIntent(request) => Ok(Self::SetIntent {
                layout_id,
                session_id,
                base_revision: ProjectRevision(request.base_revision),
                intent: Arc::new(required(request.intent, "manufacturing intent")?.try_into()?),
            }),
        }
    }
}
fn default_material_choice_to_rpc(
    choice: DefaultMaterialChoice,
) -> Result<rpc::DefaultMaterialChoiceMessage, String> {
    use rpc::default_material_choice_message::Choice;
    Ok(rpc::DefaultMaterialChoiceMessage {
        choice: Some(match choice {
            DefaultMaterialChoice::Generic { polymer_family } => {
                Choice::GenericFamily(polymer_family)
            }
            DefaultMaterialChoice::ProjectFilament {
                reference,
                profile_id,
            } => Choice::ProjectFilament(rpc::DefaultProjectFilament {
                reference: Some(reference.try_into()?),
                profile_id,
            }),
            DefaultMaterialChoice::Profile { selection } => {
                Choice::Profile((*selection).try_into()?)
            }
        }),
    })
}
fn default_material_choice_from_rpc(
    message: rpc::DefaultMaterialChoiceMessage,
) -> Result<DefaultMaterialChoice, String> {
    use rpc::default_material_choice_message::Choice;
    match required(message.choice, "default material choice")? {
        Choice::GenericFamily(polymer_family) => {
            Ok(DefaultMaterialChoice::Generic { polymer_family })
        }
        Choice::ProjectFilament(f) => Ok(DefaultMaterialChoice::ProjectFilament {
            reference: required(f.reference, "project filament reference")?.try_into()?,
            profile_id: f.profile_id,
        }),
        Choice::Profile(selection) => Ok(DefaultMaterialChoice::Profile {
            selection: Box::new(selection.try_into()?),
        }),
    }
}
fn print_priority_to_rpc(priority: PrintPriority) -> i32 {
    let value = match priority {
        PrintPriority::Balanced => rpc::PrintPriority::Balanced,
        PrintPriority::Fast => rpc::PrintPriority::Fast,
        PrintPriority::Surface => rpc::PrintPriority::Surface,
        PrintPriority::Precision => rpc::PrintPriority::Precision,
        PrintPriority::Strength => rpc::PrintPriority::Strength,
    };
    value as i32
}
fn print_priority_from_rpc(raw: i32) -> Result<PrintPriority, String> {
    match rpc::PrintPriority::try_from(raw).map_err(|_| "unknown print priority")? {
        rpc::PrintPriority::Unspecified | rpc::PrintPriority::Balanced => {
            Ok(PrintPriority::Balanced)
        }
        rpc::PrintPriority::Fast => Ok(PrintPriority::Fast),
        rpc::PrintPriority::Surface => Ok(PrintPriority::Surface),
        rpc::PrintPriority::Precision => Ok(PrintPriority::Precision),
        rpc::PrintPriority::Strength => Ok(PrintPriority::Strength),
    }
}
fn wall_order_to_rpc(order: WallOrderPolicy) -> i32 {
    let value = match order {
        WallOrderPolicy::Auto => rpc::WallOrderPolicy::Auto,
        WallOrderPolicy::InnerFirst => rpc::WallOrderPolicy::InnerFirst,
        WallOrderPolicy::OuterFirst => rpc::WallOrderPolicy::OuterFirst,
        WallOrderPolicy::InnerOuterInner => rpc::WallOrderPolicy::InnerOuterInner,
    };
    value as i32
}
fn wall_order_from_rpc(raw: i32) -> Result<WallOrderPolicy, String> {
    match rpc::WallOrderPolicy::try_from(raw).map_err(|_| "unknown wall order policy")? {
        rpc::WallOrderPolicy::Unspecified | rpc::WallOrderPolicy::Auto => Ok(WallOrderPolicy::Auto),
        rpc::WallOrderPolicy::InnerFirst => Ok(WallOrderPolicy::InnerFirst),
        rpc::WallOrderPolicy::OuterFirst => Ok(WallOrderPolicy::OuterFirst),
        rpc::WallOrderPolicy::InnerOuterInner => Ok(WallOrderPolicy::InnerOuterInner),
    }
}
fn default_intent_to_rpc(
    base_revision: ProjectRevision,
    request: DefaultIntentRequest,
) -> Result<rpc::CreateDefaultIntentRequest, String> {
    use rpc::create_default_intent_request::Material;
    Ok(rpc::CreateDefaultIntentRequest {
        base_revision: base_revision.get(),
        quality: match request.quality {
            QualityPreset::Draft => rpc::QualityPreset::Draft,
            QualityPreset::Standard => rpc::QualityPreset::Standard,
            QualityPreset::Fine => rpc::QualityPreset::Fine,
        } as i32,
        supports: match request.supports {
            SupportChoice::Automatic => rpc::SupportChoice::Automatic,
            SupportChoice::Off => rpc::SupportChoice::Off,
        } as i32,
        material: Some(match request.material {
            DefaultMaterialChoice::Generic { polymer_family } => {
                Material::GenericFamily(polymer_family)
            }
            DefaultMaterialChoice::ProjectFilament {
                reference,
                profile_id,
            } => Material::ProjectFilament(rpc::DefaultProjectFilament {
                reference: Some(reference.try_into()?),
                profile_id,
            }),
            DefaultMaterialChoice::Profile { selection } => {
                Material::Profile((*selection).try_into()?)
            }
        }),
        support_interface_material: request
            .support_interface_material
            .map(default_material_choice_to_rpc)
            .transpose()?
            .map(Box::new),
        priority: print_priority_to_rpc(request.priority),
    })
}
fn default_intent_from_rpc(
    request: rpc::CreateDefaultIntentRequest,
) -> Result<DefaultIntentRequest, String> {
    use rpc::create_default_intent_request::Material;
    let request = DefaultIntentRequest {
        quality: match rpc::QualityPreset::try_from(request.quality)
            .map_err(|_| "unknown quality preset")?
        {
            rpc::QualityPreset::Draft => QualityPreset::Draft,
            rpc::QualityPreset::Standard => QualityPreset::Standard,
            rpc::QualityPreset::Fine => QualityPreset::Fine,
            rpc::QualityPreset::Unspecified => return Err("unspecified quality preset".into()),
        },
        supports: match rpc::SupportChoice::try_from(request.supports)
            .map_err(|_| "unknown support choice")?
        {
            rpc::SupportChoice::Automatic => SupportChoice::Automatic,
            rpc::SupportChoice::Off => SupportChoice::Off,
            rpc::SupportChoice::Unspecified => return Err("unspecified support choice".into()),
        },
        material: match required(request.material, "default material")? {
            Material::GenericFamily(polymer_family) => {
                DefaultMaterialChoice::Generic { polymer_family }
            }
            Material::ProjectFilament(f) => DefaultMaterialChoice::ProjectFilament {
                reference: required(f.reference, "project filament reference")?.try_into()?,
                profile_id: f.profile_id,
            },
            Material::Profile(selection) => DefaultMaterialChoice::Profile {
                selection: Box::new(selection.try_into()?),
            },
        },
        support_interface_material: request
            .support_interface_material
            .map(|m| default_material_choice_from_rpc(*m))
            .transpose()?,
        priority: print_priority_from_rpc(request.priority)?,
    };
    request.validate().map_err(|e| e.message)?;
    Ok(request)
}
impl TryFrom<ManufacturingCommand> for rpc::CompileManufacturingRequest {
    type Error = String;
    fn try_from(value: ManufacturingCommand) -> Result<Self, String> {
        let ManufacturingCommand::Compile {
            layout_id,
            session_id,
            base_revision,
        } = value
        else {
            return Err("expected manufacturing compile command".into());
        };
        let parent = format!("sessions/{}", session_id.as_str());
        super::session_parent(&parent)?;
        Ok(Self {
            parent,
            layout_id: layout_id.as_str().into(),
            request_id: String::new(),
            base_revision: base_revision.get(),
        })
    }
}
impl TryFrom<ManufacturingCommand> for rpc::EvaluateManufacturingAlternativeRequest {
    type Error = String;
    fn try_from(value: ManufacturingCommand) -> Result<Self, String> {
        use rpc::evaluate_manufacturing_alternative_request::Construction;
        let (layout_id, session_id, base_revision, expected_context_hash, construction) =
            match value {
                ManufacturingCommand::EvaluateAlternative {
                    layout_id,
                    session_id,
                    base_revision,
                    expected_context_hash,
                    intent,
                } => (
                    layout_id,
                    session_id,
                    base_revision,
                    expected_context_hash.as_str().to_owned(),
                    Construction::Intent(Arc::unwrap_or_clone(intent).try_into()?),
                ),
                ManufacturingCommand::EvaluateInteriorPolicy {
                    layout_id,
                    session_id,
                    base_revision,
                    opportunity,
                } => (
                    layout_id,
                    session_id,
                    base_revision,
                    String::new(),
                    Construction::InteriorPolicy(opportunity.try_into()?),
                ),
                _ => return Err("expected alternative evaluation command".into()),
            };
        Ok(Self {
            parent: format!("sessions/{}", session_id.as_str()),
            layout_id: layout_id.as_str().into(),
            request_id: String::new(),
            base_revision: base_revision.get(),
            expected_context_hash,
            construction: Some(construction),
        })
    }
}
impl TryFrom<rpc::EvaluateManufacturingAlternativeRequest> for ManufacturingCommand {
    type Error = String;
    fn try_from(value: rpc::EvaluateManufacturingAlternativeRequest) -> Result<Self, String> {
        use rpc::evaluate_manufacturing_alternative_request::Construction;
        super::request_id(&value.request_id)?;
        let layout_id = PrintLayoutId::parse(value.layout_id).map_err(|e| e.to_string())?;
        let session_id = super::session_parent(&value.parent)?;
        let base_revision = ProjectRevision(value.base_revision);
        match required(value.construction, "alternative construction")? {
            Construction::Intent(intent) => Ok(Self::EvaluateAlternative {
                layout_id,
                session_id,
                base_revision,
                expected_context_hash: SourceHash::parse(value.expected_context_hash)
                    .map_err(|e| e.to_string())?,
                intent: Arc::new(intent.try_into()?),
            }),
            Construction::InteriorPolicy(opportunity) if value.expected_context_hash.is_empty() => {
                Ok(Self::EvaluateInteriorPolicy {
                    layout_id,
                    session_id,
                    base_revision,
                    opportunity: opportunity.try_into()?,
                })
            }
            Construction::IntentBlob(_) => {
                Err("staged manufacturing intent was not resolved".into())
            }
            _ => Err("scoped policy evaluation must not supply a separate intent context".into()),
        }
    }
}

impl TryFrom<rpc::ManufacturingAlternativeEvaluation> for ManufacturingAlternativeEvaluation {
    type Error = String;
    fn try_from(value: rpc::ManufacturingAlternativeEvaluation) -> Result<Self, String> {
        if value.changed_inputs.len() > 128 {
            return Err("alternative input change count exceeds limit".into());
        }
        let evaluation = Self {
            interior_policy: value
                .interior_policy
                .map(|v| InteriorPolicyAssessment::try_from(v).map(Arc::new))
                .transpose()?,
            project_id: crate::project::ProjectId::parse(value.project_id)
                .map_err(|error| error.to_string())?,
            captured_revision: ProjectRevision(value.captured_revision),
            context_hash: SourceHash::parse(value.context_hash)
                .map_err(|error| error.to_string())?,
            intent: Arc::new(required(value.intent, "alternative intent")?.try_into()?),
            changed_inputs: value
                .changed_inputs
                .into_iter()
                .map(|change| {
                    Ok(ManufacturingInputChange {
                        group: match rpc::ManufacturingInputGroup::try_from(change.group)
                            .map_err(|_| "unknown input group")?
                        {
                            rpc::ManufacturingInputGroup::Hardware => {
                                ManufacturingInputGroup::Hardware
                            }
                            rpc::ManufacturingInputGroup::MaterialProfile => {
                                ManufacturingInputGroup::MaterialProfile
                            }
                            rpc::ManufacturingInputGroup::Printer => {
                                ManufacturingInputGroup::Printer
                            }
                            rpc::ManufacturingInputGroup::Recipe => ManufacturingInputGroup::Recipe,
                            _ => return Err("unspecified input group".to_string()),
                        },
                        path: change.path,
                        before: change.before,
                        after: change.after,
                    })
                })
                .collect::<Result<_, String>>()?,
            changed_inputs_complete: value.changed_inputs_complete,
            record: required(value.record, "alternative record")?.try_into()?,
            report: required(value.report, "alternative report")?.try_into()?,
            provenance: required(value.provenance, "alternative provenance")?.try_into()?,
            resource: super::artifact_to_view(
                required(value.resource, "alternative resource")?,
                MAX_MANUFACTURING_BUNDLE_BYTES as u64,
            )?,
            replay_display: required(value.replay_display, "alternative replay")?.try_into()?,
        };
        evaluation.validate().map_err(|error| error.to_string())?;
        super::operation::validate_verified(
            &evaluation.record,
            &evaluation.report,
            &evaluation.provenance,
            Some(&evaluation.replay_display),
        )?;
        Ok(evaluation)
    }
}
impl TryFrom<ManufacturingAlternativeEvaluation> for rpc::ManufacturingAlternativeEvaluation {
    type Error = String;
    fn try_from(value: ManufacturingAlternativeEvaluation) -> Result<Self, String> {
        value.validate().map_err(|error| error.to_string())?;
        super::operation::validate_verified(
            &value.record,
            &value.report,
            &value.provenance,
            Some(&value.replay_display),
        )?;
        Ok(Self {
            interior_policy: value
                .interior_policy
                .map(|v| Arc::unwrap_or_clone(v).try_into())
                .transpose()?,
            project_id: value.project_id.as_str().into(),
            captured_revision: value.captured_revision.get(),
            context_hash: value.context_hash.as_str().into(),
            intent: Some(Arc::unwrap_or_clone(value.intent).try_into()?),
            changed_inputs: value
                .changed_inputs
                .into_iter()
                .map(|change| rpc::ManufacturingInputChange {
                    group: match change.group {
                        ManufacturingInputGroup::Hardware => rpc::ManufacturingInputGroup::Hardware,
                        ManufacturingInputGroup::MaterialProfile => {
                            rpc::ManufacturingInputGroup::MaterialProfile
                        }
                        ManufacturingInputGroup::Printer => rpc::ManufacturingInputGroup::Printer,
                        ManufacturingInputGroup::Recipe => rpc::ManufacturingInputGroup::Recipe,
                    } as i32,
                    path: change.path,
                    before: change.before,
                    after: change.after,
                })
                .collect(),
            changed_inputs_complete: value.changed_inputs_complete,
            record: Some(value.record.try_into()?),
            report: Some(value.report.try_into()?),
            provenance: Some(value.provenance.try_into()?),
            resource: Some(super::artifact_from_view(
                value.resource,
                MAX_MANUFACTURING_BUNDLE_BYTES as u64,
            )?),
            replay_display: Some(value.replay_display.try_into()?),
        })
    }
}
impl TryFrom<rpc::CompileManufacturingRequest> for ManufacturingCommand {
    type Error = String;
    fn try_from(value: rpc::CompileManufacturingRequest) -> Result<Self, String> {
        super::request_id(&value.request_id)?;
        Ok(Self::Compile {
            layout_id: PrintLayoutId::parse(value.layout_id).map_err(|e| e.to_string())?,
            session_id: super::session_parent(&value.parent)?,
            base_revision: ProjectRevision(value.base_revision),
        })
    }
}
impl TryFrom<ManufacturingCommand> for rpc::VerifyManufacturingRequest {
    type Error = String;
    fn try_from(value: ManufacturingCommand) -> Result<Self, String> {
        let ManufacturingCommand::Inspect {
            layout_id,
            session_id,
            base_revision,
            output,
        } = value
        else {
            return Err("expected manufacturing inspect command".into());
        };
        let parent = format!("sessions/{}", session_id.as_str());
        super::session_parent(&parent)?;
        Ok(Self {
            parent,
            layout_id: layout_id.as_str().into(),
            request_id: String::new(),
            base_revision: base_revision.get(),
            output: rpc::VerificationOutput::try_from(output)? as i32,
        })
    }
}
impl TryFrom<rpc::VerifyManufacturingRequest> for ManufacturingCommand {
    type Error = String;
    fn try_from(value: rpc::VerifyManufacturingRequest) -> Result<Self, String> {
        super::request_id(&value.request_id)?;
        Ok(Self::Inspect {
            layout_id: PrintLayoutId::parse(value.layout_id).map_err(|e| e.to_string())?,
            session_id: super::session_parent(&value.parent)?,
            base_revision: ProjectRevision(value.base_revision),
            output: rpc::VerificationOutput::try_from(value.output)
                .map_err(|_| "unknown verification output")?
                .try_into()?,
        })
    }
}
impl TryFrom<ManufacturingCommand> for rpc::PreflightManufacturingRequest {
    type Error = String;
    fn try_from(value: ManufacturingCommand) -> Result<Self, String> {
        let ManufacturingCommand::Preflight {
            layout_id,
            session_id,
            base_revision,
        } = value
        else {
            return Err("expected manufacturing preflight command".into());
        };
        let parent = format!("sessions/{}", session_id.as_str());
        super::session_parent(&parent)?;
        Ok(Self {
            parent,
            layout_id: layout_id.as_str().into(),
            request_id: String::new(),
            base_revision: base_revision.get(),
        })
    }
}
impl TryFrom<rpc::PreflightManufacturingRequest> for ManufacturingCommand {
    type Error = String;
    fn try_from(value: rpc::PreflightManufacturingRequest) -> Result<Self, String> {
        super::request_id(&value.request_id)?;
        Ok(Self::Preflight {
            layout_id: PrintLayoutId::parse(value.layout_id).map_err(|e| e.to_string())?,
            session_id: super::session_parent(&value.parent)?,
            base_revision: ProjectRevision(value.base_revision),
        })
    }
}
impl TryFrom<rpc::RetractionPolicy> for RetractionPolicy {
    type Error = String;
    fn try_from(value: rpc::RetractionPolicy) -> Result<Self, String> {
        use rpc::retraction_policy::Policy;
        let policy = match required(value.policy, "retraction policy")? {
            Policy::Disabled(_) => Self::Disabled,
            Policy::Enabled(p) => Self::Enabled {
                distance_mm: p.distance_mm,
                speed_mm_s: p.speed_mm_s,
                minimum_travel_mm: p.minimum_travel_mm,
                z_hop_mm: p.z_hop_mm,
                wipe_distance_mm: p.wipe_distance_mm,
                z_hop_style: match rpc::ZHopStyle::try_from(p.z_hop_style)
                    .map_err(|_| "unknown Z-hop style")?
                {
                    rpc::ZHopStyle::Vertical => ZHopStyle::Vertical,
                    rpc::ZHopStyle::Sloped => ZHopStyle::Sloped,
                    rpc::ZHopStyle::Unspecified => return Err("unspecified Z-hop style".into()),
                },
            },
        };
        policy.validate().map_err(|e| e.to_string())?;
        Ok(policy)
    }
}
impl TryFrom<RetractionPolicy> for rpc::RetractionPolicy {
    type Error = String;
    fn try_from(value: RetractionPolicy) -> Result<Self, String> {
        value.validate().map_err(|e| e.to_string())?;
        use rpc::retraction_policy::Policy;
        Ok(Self {
            policy: Some(match value {
                RetractionPolicy::Disabled => Policy::Disabled(rpc::RetractionDisabled {}),
                RetractionPolicy::Enabled {
                    distance_mm,
                    speed_mm_s,
                    minimum_travel_mm,
                    z_hop_mm,
                    wipe_distance_mm,
                    z_hop_style,
                } => Policy::Enabled(rpc::RetractionEnabled {
                    distance_mm,
                    speed_mm_s,
                    minimum_travel_mm,
                    z_hop_mm,
                    wipe_distance_mm,
                    z_hop_style: match z_hop_style {
                        ZHopStyle::Vertical => rpc::ZHopStyle::Vertical,
                        ZHopStyle::Sloped => rpc::ZHopStyle::Sloped,
                    } as i32,
                }),
            }),
        })
    }
}
impl TryFrom<rpc::ProcessPolicy> for ProcessPolicy {
    type Error = String;
    fn try_from(value: rpc::ProcessPolicy) -> Result<Self, String> {
        valid(
            Self {
                first_layer_speed_factor: value.first_layer_speed_factor,
                first_layer_flow_factor: value.first_layer_flow_factor,
                fan_first_layers: value
                    .fan_first_layers
                    .try_into()
                    .map_err(|_| "fan PWM exceeds 255")?,
                fan_after_first_layers: value
                    .fan_after_first_layers
                    .try_into()
                    .map_err(|_| "fan PWM exceeds 255")?,
                bridge_speed_factor: value.bridge_speed_factor,
                bridge_flow_factor: value.bridge_flow_factor,
                bridge_fan_pwm: value
                    .bridge_fan_pwm
                    .try_into()
                    .map_err(|_| "fan PWM exceeds 255")?,
                max_bridge_span_mm: value.max_bridge_span_mm,
                retraction: required(value.retraction, "retraction policy")?.try_into()?,
                minimum_layer_time_s: value.minimum_layer_time_s,
                minimum_print_speed_mm_s: value.minimum_print_speed_mm_s,
                fan_short_layer_time_s: value.fan_short_layer_time_s,
                fan_short_layer_pwm: value
                    .fan_short_layer_pwm
                    .try_into()
                    .map_err(|_| "fan PWM exceeds 255")?,
                fan_ramp_layers: value.fan_ramp_layers,
                avoid_crossing_walls: value.avoid_crossing_walls,
            },
            Self::validate,
        )
    }
}
impl TryFrom<ProcessPolicy> for rpc::ProcessPolicy {
    type Error = String;
    fn try_from(value: ProcessPolicy) -> Result<Self, String> {
        value.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            first_layer_speed_factor: value.first_layer_speed_factor,
            first_layer_flow_factor: value.first_layer_flow_factor,
            fan_first_layers: value.fan_first_layers.into(),
            fan_after_first_layers: value.fan_after_first_layers.into(),
            bridge_speed_factor: value.bridge_speed_factor,
            bridge_flow_factor: value.bridge_flow_factor,
            bridge_fan_pwm: value.bridge_fan_pwm.into(),
            max_bridge_span_mm: value.max_bridge_span_mm,
            retraction: Some(value.retraction.try_into()?),
            minimum_layer_time_s: value.minimum_layer_time_s,
            minimum_print_speed_mm_s: value.minimum_print_speed_mm_s,
            fan_short_layer_time_s: value.fan_short_layer_time_s,
            fan_short_layer_pwm: value.fan_short_layer_pwm.into(),
            fan_ramp_layers: value.fan_ramp_layers,
            avoid_crossing_walls: value.avoid_crossing_walls,
        })
    }
}
impl TryFrom<rpc::SupportPolicy> for SupportPolicy {
    type Error = String;
    fn try_from(value: rpc::SupportPolicy) -> Result<Self, String> {
        use rpc::support_policy::Policy;
        valid(
            match required(value.policy, "support policy")? {
                Policy::Disabled(_) => Self::Disabled,
                Policy::Breakaway(p) => Self::Breakaway {
                    density: p.density,
                    xy_clearance_mm: p.xy_clearance_mm,
                    z_gap_mm: p.z_gap_mm,
                    interface_thickness_mm: p.interface_thickness_mm,
                    build_plate_only: p.build_plate_only,
                    overhang_threshold_deg: if p.overhang_threshold_deg == 0.0 {
                        DEFAULT_OVERHANG_THRESHOLD_DEG
                    } else {
                        p.overhang_threshold_deg
                    },
                },
            },
            Self::validate,
        )
    }
}
impl TryFrom<SupportPolicy> for rpc::SupportPolicy {
    type Error = String;
    fn try_from(value: SupportPolicy) -> Result<Self, String> {
        value.validate().map_err(|e| e.to_string())?;
        use rpc::support_policy::Policy;
        Ok(Self {
            policy: Some(match value {
                SupportPolicy::Disabled => Policy::Disabled(rpc::SupportsDisabled {}),
                SupportPolicy::Breakaway {
                    density,
                    xy_clearance_mm,
                    z_gap_mm,
                    interface_thickness_mm,
                    build_plate_only,
                    overhang_threshold_deg,
                } => Policy::Breakaway(rpc::BreakawaySupports {
                    density,
                    xy_clearance_mm,
                    z_gap_mm,
                    interface_thickness_mm,
                    build_plate_only,
                    overhang_threshold_deg,
                }),
            }),
        })
    }
}
impl TryFrom<rpc::PreflightReport> for PreflightReport {
    type Error = String;
    fn try_from(value: rpc::PreflightReport) -> Result<Self, String> {
        if value.checks.len() > 256 {
            return Err("preflight check limit exceeded".into());
        }
        valid(
            Self {
                input_revision: ProjectRevision(value.input_revision),
                disposition: match rpc::PreflightDisposition::try_from(value.disposition) {
                    Ok(rpc::PreflightDisposition::PreflightAdmitted) => {
                        PreflightDisposition::Admitted
                    }
                    Ok(rpc::PreflightDisposition::PreflightRefused) => {
                        PreflightDisposition::Refused
                    }
                    Ok(rpc::PreflightDisposition::PreflightUnresolved) => {
                        PreflightDisposition::Unresolved
                    }
                    _ => return Err("unknown preflight disposition".into()),
                },
                software_only: value.software_only,
                checks: value
                    .checks
                    .into_iter()
                    .map(|check| {
                        Ok(PreflightCheck {
                            code: check.code,
                            message: check.message,
                            evidence: match rpc::PreflightEvidence::try_from(check.evidence) {
                                Ok(rpc::PreflightEvidence::PreflightNotEvaluated) => {
                                    PreflightEvidence::NotEvaluated
                                }
                                Ok(rpc::PreflightEvidence::PreflightCertified) => {
                                    PreflightEvidence::Certified
                                }
                                Ok(rpc::PreflightEvidence::PreflightUnsupported) => {
                                    PreflightEvidence::Unsupported
                                }
                                Ok(rpc::PreflightEvidence::PreflightIndeterminate) => {
                                    PreflightEvidence::Indeterminate
                                }
                                Ok(rpc::PreflightEvidence::PreflightTolerant) => {
                                    PreflightEvidence::Tolerant
                                }
                                Ok(rpc::PreflightEvidence::PreflightFailed) => {
                                    PreflightEvidence::Failed
                                }
                                _ => return Err("unknown preflight evidence".into()),
                            },
                            required: required(check.required, "preflight check required policy")?,
                            occurrence_id: check
                                .occurrence_id
                                .map(crate::geometry::OccurrenceId::new)
                                .transpose()
                                .map_err(|e| e.to_string())?,
                            face_id: check
                                .face_id
                                .map(crate::geometry::FaceId::parse)
                                .transpose()
                                .map_err(|e| e.to_string())?,
                            severity: match rpc::PreflightSeverity::try_from(check.severity) {
                                Ok(rpc::PreflightSeverity::PreflightError) => {
                                    PreflightSeverity::Error
                                }
                                Ok(rpc::PreflightSeverity::PreflightWarning) => {
                                    PreflightSeverity::Warning
                                }
                                Ok(rpc::PreflightSeverity::PreflightInfo) => {
                                    PreflightSeverity::Info
                                }
                                _ => return Err("unknown preflight severity".into()),
                            },
                        })
                    })
                    .collect::<Result<Vec<_>, String>>()?,
            },
            Self::validate,
        )
    }
}
impl TryFrom<PreflightReport> for rpc::PreflightReport {
    type Error = String;
    fn try_from(value: PreflightReport) -> Result<Self, String> {
        value.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            input_revision: value.input_revision.get(),
            disposition: match value.disposition {
                PreflightDisposition::Admitted => rpc::PreflightDisposition::PreflightAdmitted,
                PreflightDisposition::Refused => rpc::PreflightDisposition::PreflightRefused,
                PreflightDisposition::Unresolved => rpc::PreflightDisposition::PreflightUnresolved,
            } as i32,
            software_only: value.software_only,
            checks: value
                .checks
                .into_iter()
                .map(|check| rpc::PreflightCheck {
                    code: check.code,
                    message: check.message,
                    evidence: match check.evidence {
                        PreflightEvidence::NotEvaluated => {
                            rpc::PreflightEvidence::PreflightNotEvaluated
                        }
                        PreflightEvidence::Certified => rpc::PreflightEvidence::PreflightCertified,
                        PreflightEvidence::Unsupported => {
                            rpc::PreflightEvidence::PreflightUnsupported
                        }
                        PreflightEvidence::Indeterminate => {
                            rpc::PreflightEvidence::PreflightIndeterminate
                        }
                        PreflightEvidence::Tolerant => rpc::PreflightEvidence::PreflightTolerant,
                        PreflightEvidence::Failed => rpc::PreflightEvidence::PreflightFailed,
                    } as i32,
                    required: Some(check.required),
                    occurrence_id: check.occurrence_id.map(|id| id.get()),
                    face_id: check.face_id.map(|id| id.as_str().to_owned()),
                    severity: match check.severity {
                        PreflightSeverity::Error => rpc::PreflightSeverity::PreflightError,
                        PreflightSeverity::Warning => rpc::PreflightSeverity::PreflightWarning,
                        PreflightSeverity::Info => rpc::PreflightSeverity::PreflightInfo,
                    } as i32,
                })
                .collect(),
        })
    }
}

impl TryFrom<rpc::PrinterCoordinateFrame> for PrinterCoordinateFrame {
    type Error = String;
    fn try_from(value: rpc::PrinterCoordinateFrame) -> Result<Self, String> {
        match value {
            rpc::PrinterCoordinateFrame::RightHandedMillimetres => Ok(Self::RightHandedMillimetres),
            _ => Err("unsupported printer coordinate frame".into()),
        }
    }
}
impl TryFrom<PrinterCoordinateFrame> for rpc::PrinterCoordinateFrame {
    type Error = String;
    fn try_from(value: PrinterCoordinateFrame) -> Result<Self, String> {
        match value {
            PrinterCoordinateFrame::RightHandedMillimetres => Ok(Self::RightHandedMillimetres),
        }
    }
}
impl TryFrom<rpc::MotionSpace> for MotionSpace {
    type Error = String;
    fn try_from(value: rpc::MotionSpace) -> Result<Self, String> {
        match value {
            rpc::MotionSpace::CartesianXyz => Ok(Self::CartesianXyz),
            _ => Err("unsupported motion space".into()),
        }
    }
}
impl TryFrom<MotionSpace> for rpc::MotionSpace {
    type Error = String;
    fn try_from(value: MotionSpace) -> Result<Self, String> {
        match value {
            MotionSpace::CartesianXyz => Ok(Self::CartesianXyz),
        }
    }
}
impl TryFrom<rpc::OutputDialect> for OutputDialect {
    type Error = String;
    fn try_from(value: rpc::OutputDialect) -> Result<Self, String> {
        match value {
            rpc::OutputDialect::CartesianAbsoluteGcodeV1 => Ok(Self::CartesianAbsoluteGcodeV1),
            rpc::OutputDialect::Marlin2SingleExtruderGcodeV1 => {
                Ok(Self::Marlin2SingleExtruderGcodeV1)
            }
            rpc::OutputDialect::Marlin2FixedDualGcodeV1 => Ok(Self::Marlin2FixedDualGcodeV1),
            rpc::OutputDialect::PrusaMarlinSingleExtruderGcodeV1 => {
                Ok(Self::PrusaMarlinSingleExtruderGcodeV1)
            }
            rpc::OutputDialect::KlipperSingleExtruderGcodeV1 => {
                Ok(Self::KlipperSingleExtruderGcodeV1)
            }
            rpc::OutputDialect::BambuLabGcode3mfV1 => Ok(Self::BambuLabGcode3mfV1),
            _ => Err("unsupported output dialect".into()),
        }
    }
}
impl TryFrom<OutputDialect> for rpc::OutputDialect {
    type Error = String;
    fn try_from(value: OutputDialect) -> Result<Self, String> {
        match value {
            OutputDialect::CartesianAbsoluteGcodeV1 => Ok(Self::CartesianAbsoluteGcodeV1),
            OutputDialect::Marlin2SingleExtruderGcodeV1 => Ok(Self::Marlin2SingleExtruderGcodeV1),
            OutputDialect::Marlin2FixedDualGcodeV1 => Ok(Self::Marlin2FixedDualGcodeV1),
            OutputDialect::PrusaMarlinSingleExtruderGcodeV1 => {
                Ok(Self::PrusaMarlinSingleExtruderGcodeV1)
            }
            OutputDialect::KlipperSingleExtruderGcodeV1 => Ok(Self::KlipperSingleExtruderGcodeV1),
            OutputDialect::BambuLabGcode3mfV1 => Ok(Self::BambuLabGcode3mfV1),
        }
    }
}
impl TryFrom<rpc::PrinterCapabilities> for PrinterCapabilities {
    type Error = String;
    fn try_from(value: rpc::PrinterCapabilities) -> Result<Self, String> {
        valid(
            Self {
                motion_space: rpc::MotionSpace::try_from(value.motion_space)
                    .map_err(|e| e.to_string())?
                    .try_into()?,
                extruders: value.extruders,
                output_dialect: rpc::OutputDialect::try_from(value.output_dialect)
                    .map_err(|e| e.to_string())?
                    .try_into()?,
                generated_supports: value.generated_supports,
                arc_moves: value.arc_moves,
            },
            Self::validate,
        )
    }
}
impl TryFrom<PrinterCapabilities> for rpc::PrinterCapabilities {
    type Error = String;
    fn try_from(value: PrinterCapabilities) -> Result<Self, String> {
        value.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            motion_space: rpc::MotionSpace::try_from(value.motion_space)? as i32,
            extruders: value.extruders,
            output_dialect: rpc::OutputDialect::try_from(value.output_dialect)? as i32,
            generated_supports: value.generated_supports,
            arc_moves: value.arc_moves,
        })
    }
}
impl TryFrom<rpc::MachineComponentRole> for MachineComponentRole {
    type Error = String;
    fn try_from(value: rpc::MachineComponentRole) -> Result<Self, String> {
        match value {
            rpc::MachineComponentRole::Bed => Ok(Self::Bed),
            rpc::MachineComponentRole::Toolhead => Ok(Self::Toolhead),
            rpc::MachineComponentRole::Fixture => Ok(Self::Fixture),
            _ => Err("unsupported machine component role".into()),
        }
    }
}
impl TryFrom<MachineComponentRole> for rpc::MachineComponentRole {
    type Error = String;
    fn try_from(value: MachineComponentRole) -> Result<Self, String> {
        Ok(match value {
            MachineComponentRole::Bed => Self::Bed,
            MachineComponentRole::Toolhead => Self::Toolhead,
            MachineComponentRole::Fixture => Self::Fixture,
        })
    }
}
fn validate_shape(value: &MachineComponentShape) -> Result<(), String> {
    match value {
        MachineComponentShape::Box { bounds_mm } => {
            bounds_mm.validate().map_err(|e| e.to_string())?;
            if (0..3).any(|i| {
                bounds_mm.min[i] >= bounds_mm.max[i]
                    || !(bounds_mm.max[i] - bounds_mm.min[i]).is_finite()
            }) {
                return Err("component box must have finite positive dimensions".into());
            }
        }
        MachineComponentShape::Cylinder {
            radius_mm,
            height_mm,
        } => {
            if [*radius_mm, *height_mm]
                .iter()
                .any(|v| !v.is_finite() || *v <= 0.0)
            {
                return Err("component cylinder must have finite positive dimensions".into());
            }
        }
    }
    Ok(())
}
impl TryFrom<rpc::MachineComponentShape> for MachineComponentShape {
    type Error = String;
    fn try_from(value: rpc::MachineComponentShape) -> Result<Self, String> {
        use rpc::machine_component_shape::Shape;
        let shape = match required(value.shape, "machine component shape")? {
            Shape::Box(bounds) => Self::Box {
                bounds_mm: bounds.try_into()?,
            },
            Shape::Cylinder(cylinder) => Self::Cylinder {
                radius_mm: cylinder.radius_mm,
                height_mm: cylinder.height_mm,
            },
        };
        validate_shape(&shape)?;
        Ok(shape)
    }
}
impl TryFrom<MachineComponentShape> for rpc::MachineComponentShape {
    type Error = String;
    fn try_from(value: MachineComponentShape) -> Result<Self, String> {
        use rpc::machine_component_shape::Shape;
        validate_shape(&value)?;
        Ok(Self {
            shape: Some(match value {
                MachineComponentShape::Box { bounds_mm } => Shape::Box(bounds_mm.try_into()?),
                MachineComponentShape::Cylinder {
                    radius_mm,
                    height_mm,
                } => Shape::Cylinder(rpc::CylinderComponentShape {
                    radius_mm,
                    height_mm,
                }),
            }),
        })
    }
}
impl TryFrom<rpc::MachineComponent> for MachineComponent {
    type Error = String;
    fn try_from(value: rpc::MachineComponent) -> Result<Self, String> {
        valid(
            Self {
                id: value.id,
                role: rpc::MachineComponentRole::try_from(value.role)
                    .map_err(|e| e.to_string())?
                    .try_into()?,
                pose: required(value.pose, "component pose")?.try_into()?,
                shape: required(value.shape, "component shape")?.try_into()?,
            },
            Self::validate,
        )
    }
}
impl TryFrom<MachineComponent> for rpc::MachineComponent {
    type Error = String;
    fn try_from(value: MachineComponent) -> Result<Self, String> {
        value.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            id: value.id,
            role: rpc::MachineComponentRole::try_from(value.role)? as i32,
            pose: Some(value.pose.try_into()?),
            shape: Some(value.shape.try_into()?),
        })
    }
}
impl TryFrom<rpc::JobWorkflow> for JobWorkflow {
    type Error = String;
    fn try_from(value: rpc::JobWorkflow) -> Result<Self, String> {
        use rpc::job_workflow::Workflow;
        let result = match required(value.workflow, "job workflow selection")? {
            Workflow::DiagnosticBodyOnly(_) => Self::DiagnosticBodyOnly,
            Workflow::FixedDualMarlin(job) => Self::FixedDualMarlin {
                job: job.try_into()?,
            },
            Workflow::CompleteMarlin(job) => {
                if rpc::HomingCoordinateContract::try_from(job.homing_contract)
                    .map_err(|e| e.to_string())?
                    != rpc::HomingCoordinateContract::MarlinNativeCartesian
                {
                    return Err("unsupported homing coordinate contract".into());
                }
                Self::CompleteMarlin {
                    job: SingleExtruderJob {
                        machine_id: job.machine_id,
                        firmware_version: job.firmware_version,
                        homing_contract: HomingCoordinateContract::MarlinNativeCartesian,
                        home_position_mm: required(job.home_position_mm, "home position")?
                            .try_into()?,
                        nozzle_temperature_c: job.nozzle_temperature_c,
                        bed_temperature_c: job.bed_temperature_c,
                        minimum_extrusion_temperature_c: job.minimum_extrusion_temperature_c,
                        maximum_nozzle_temperature_c: job.maximum_nozzle_temperature_c,
                        maximum_bed_temperature_c: job.maximum_bed_temperature_c,
                        prime_start_mm: required(job.prime_start_mm, "prime start")?.try_into()?,
                        prime_end_mm: required(job.prime_end_mm, "prime end")?.try_into()?,
                        prime_filament_length_mm: job.prime_filament_length_mm,
                        prime_speed_mm_s: job.prime_speed_mm_s,
                        park_xy_mm: <[f64; 2]>::try_from(job.park_xy_mm.as_slice())
                            .map_err(|_| "park XY requires exactly two values".to_string())?,
                        park_clearance_mm: job.park_clearance_mm,
                        lifecycle: super::hardware::lifecycle_from_rpc(required(
                            job.lifecycle,
                            "firmware lifecycle",
                        )?)?,
                        first_layer_nozzle_temperature_c: job.first_layer_nozzle_temperature_c,
                        first_layer_bed_temperature_c: job.first_layer_bed_temperature_c,
                        timing_model: job.timing_model.map(|m| PrintTimeModel {
                            acceleration_mm_s2: m.acceleration_mm_s2,
                            junction_deviation_mm: m.junction_deviation_mm,
                        }),
                        delivery: job.delivery.map(delivery_from_rpc).transpose()?,
                    },
                }
            }
        };
        if let Self::CompleteMarlin { job } = &result {
            job.validate_declaration().map_err(|e| e.to_string())?;
        }
        Ok(result)
    }
}
impl TryFrom<JobWorkflow> for rpc::JobWorkflow {
    type Error = String;
    fn try_from(value: JobWorkflow) -> Result<Self, String> {
        use rpc::job_workflow::Workflow;
        if let JobWorkflow::CompleteMarlin { job } = &value {
            job.validate_declaration().map_err(|e| e.to_string())?;
        }
        Ok(Self {
            workflow: Some(match value {
                JobWorkflow::DiagnosticBodyOnly => {
                    Workflow::DiagnosticBodyOnly(rpc::DiagnosticBodyOnly {})
                }
                JobWorkflow::FixedDualMarlin { job } => Workflow::FixedDualMarlin(job.try_into()?),
                JobWorkflow::CompleteMarlin { job } => {
                    Workflow::CompleteMarlin(rpc::SingleExtruderJob {
                        machine_id: job.machine_id,
                        firmware_version: job.firmware_version,
                        homing_contract: rpc::HomingCoordinateContract::MarlinNativeCartesian
                            as i32,
                        home_position_mm: Some(job.home_position_mm.try_into()?),
                        nozzle_temperature_c: job.nozzle_temperature_c,
                        bed_temperature_c: job.bed_temperature_c,
                        minimum_extrusion_temperature_c: job.minimum_extrusion_temperature_c,
                        maximum_nozzle_temperature_c: job.maximum_nozzle_temperature_c,
                        maximum_bed_temperature_c: job.maximum_bed_temperature_c,
                        prime_start_mm: Some(job.prime_start_mm.try_into()?),
                        prime_end_mm: Some(job.prime_end_mm.try_into()?),
                        prime_filament_length_mm: job.prime_filament_length_mm,
                        prime_speed_mm_s: job.prime_speed_mm_s,
                        park_xy_mm: job.park_xy_mm.to_vec(),
                        park_clearance_mm: job.park_clearance_mm,
                        lifecycle: Some(super::hardware::lifecycle_to_rpc(job.lifecycle)),
                        first_layer_nozzle_temperature_c: job.first_layer_nozzle_temperature_c,
                        first_layer_bed_temperature_c: job.first_layer_bed_temperature_c,
                        timing_model: job.timing_model.map(|m| rpc::PrintTimeModel {
                            acceleration_mm_s2: m.acceleration_mm_s2,
                            junction_deviation_mm: m.junction_deviation_mm,
                        }),
                        delivery: job.delivery.map(delivery_to_rpc),
                    })
                }
            }),
        })
    }
}
const BAMBU_PLATES: [(rpc::BambuPlate, BambuPlate); 4] = [
    (rpc::BambuPlate::Cool, BambuPlate::CoolPlate),
    (rpc::BambuPlate::Engineering, BambuPlate::EngineeringPlate),
    (rpc::BambuPlate::HighTemp, BambuPlate::HighTempPlate),
    (rpc::BambuPlate::TexturedPei, BambuPlate::TexturedPeiPlate),
];
fn ams_slot_from_rpc(value: rpc::AmsSlot) -> Result<AmsSlot, String> {
    let display_srgb = value
        .display_srgb
        .map(|packed| {
            if packed > 0x00FF_FFFF {
                return Err("AMS slot display_srgb exceeds 24-bit RGB range".to_string());
            }
            Ok([
                ((packed >> 16) & 0xFF) as u8,
                ((packed >> 8) & 0xFF) as u8,
                (packed & 0xFF) as u8,
            ])
        })
        .transpose()?;
    Ok(AmsSlot {
        polymer_family: value.polymer_family,
        display_srgb,
        filament_diameter_mm: value.filament_diameter_mm,
        nozzle_temperature_c: value.nozzle_temperature_c,
        first_layer_nozzle_temperature_c: value.first_layer_nozzle_temperature_c,
        flush_temperature_c: value.flush_temperature_c,
        flush_volumetric_speed_mm3_s: value.flush_volumetric_speed_mm3_s,
        cost_per_kg_usd: value.cost_per_kg_usd,
    })
}
fn ams_slot_to_rpc(value: AmsSlot) -> rpc::AmsSlot {
    rpc::AmsSlot {
        polymer_family: value.polymer_family,
        display_srgb: value
            .display_srgb
            .map(|[r, g, b]| (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b)),
        filament_diameter_mm: value.filament_diameter_mm,
        nozzle_temperature_c: value.nozzle_temperature_c,
        first_layer_nozzle_temperature_c: value.first_layer_nozzle_temperature_c,
        flush_temperature_c: value.flush_temperature_c,
        flush_volumetric_speed_mm3_s: value.flush_volumetric_speed_mm3_s,
        cost_per_kg_usd: value.cost_per_kg_usd,
    }
}
fn ams_tower_from_rpc(value: rpc::AmsPrimeTower) -> Result<AmsPrimeTower, String> {
    let pair = |v: Vec<f64>, what: &str| -> Result<[f64; 2], String> {
        v.try_into()
            .map_err(|_| format!("AMS prime tower {what} needs two values"))
    };
    Ok(AmsPrimeTower {
        origin_xy_mm: pair(value.origin_xy_mm, "origin")?,
        size_xy_mm: pair(value.size_xy_mm, "size")?,
        bead_width_mm: value.bead_width_mm,
        prime_volume_mm3: value.prime_volume_mm3,
        print_speed_mm_s: value.print_speed_mm_s,
    })
}
fn ams_tower_to_rpc(value: AmsPrimeTower) -> rpc::AmsPrimeTower {
    rpc::AmsPrimeTower {
        origin_xy_mm: value.origin_xy_mm.to_vec(),
        size_xy_mm: value.size_xy_mm.to_vec(),
        bead_width_mm: value.bead_width_mm,
        prime_volume_mm3: value.prime_volume_mm3,
        print_speed_mm_s: value.print_speed_mm_s,
    }
}
fn ams_from_rpc(value: rpc::BambuAms) -> Result<BambuAms, String> {
    let slot_opt = |v: Option<u32>, what: &str| -> Result<Option<u8>, String> {
        v.map(|s| u8::try_from(s).map_err(|_| format!("AMS {what} exceeds u8")))
            .transpose()
    };
    let occurrence_slots = value
        .occurrence_slots
        .into_iter()
        .map(|entry| {
            let slot = u8::try_from(entry.slot)
                .map_err(|_| "AMS occurrence slot exceeds u8".to_string())?;
            Ok(AmsOccurrenceSlot {
                occurrence_id: OccurrenceId::new(entry.occurrence_id).map_err(|e| e.to_string())?,
                slot,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    let ams = BambuAms {
        slots: value
            .slots
            .into_iter()
            .map(ams_slot_from_rpc)
            .collect::<Result<_, _>>()?,
        support_slot: slot_opt(value.support_slot, "support_slot")?,
        support_interface_slot: slot_opt(value.support_interface_slot, "support_interface_slot")?,
        occurrence_slots,
        flush_volumes_mm3: value.flush_volumes_mm3,
        prime_tower: value.prime_tower.map(ams_tower_from_rpc).transpose()?,
        flush_into_infill: value.flush_into_infill,
        flush_into_support: value.flush_into_support,
    };
    ams.validate_declaration().map_err(|e| e.to_string())?;
    Ok(ams)
}
fn ams_to_rpc(value: BambuAms) -> rpc::BambuAms {
    rpc::BambuAms {
        slots: value.slots.into_iter().map(ams_slot_to_rpc).collect(),
        support_slot: value.support_slot.map(u32::from),
        support_interface_slot: value.support_interface_slot.map(u32::from),
        occurrence_slots: value
            .occurrence_slots
            .into_iter()
            .map(|entry| rpc::AmsOccurrenceSlot {
                occurrence_id: entry.occurrence_id.get(),
                slot: u32::from(entry.slot),
            })
            .collect(),
        flush_volumes_mm3: value.flush_volumes_mm3,
        prime_tower: value.prime_tower.map(ams_tower_to_rpc),
        flush_into_infill: value.flush_into_infill,
        flush_into_support: value.flush_into_support,
    }
}
pub(super) fn delivery_from_rpc(value: rpc::DeliveryPackage) -> Result<DeliveryPackage, String> {
    use rpc::delivery_package::Package;
    let package = match required(value.package, "delivery package")? {
        Package::BambuGcode3mf(p) => {
            let plate = rpc::BambuPlate::try_from(p.plate).map_err(|e| e.to_string())?;
            DeliveryPackage::BambuGcode3mf {
                printer_model_id: p.printer_model_id,
                printer_model: p.printer_model,
                plate: BAMBU_PLATES
                    .iter()
                    .find(|(wire, _)| *wire == plate)
                    .map(|(_, plate)| *plate)
                    .ok_or("unspecified Bambu plate")?,
                series: match rpc::BambuSeries::try_from(p.series).map_err(|e| e.to_string())? {
                    rpc::BambuSeries::A1 => BambuSeries::A1,
                    rpc::BambuSeries::P1X1 => BambuSeries::P1X1,
                    rpc::BambuSeries::Unspecified => return Err("unspecified Bambu series".into()),
                },
                ams: p.ams.map(ams_from_rpc).transpose()?,
            }
        }
    };
    package.validate().map_err(|e| e.to_string())?;
    Ok(package)
}
pub(super) fn delivery_to_rpc(value: DeliveryPackage) -> rpc::DeliveryPackage {
    use rpc::delivery_package::Package;
    match value {
        DeliveryPackage::BambuGcode3mf {
            printer_model_id,
            printer_model,
            plate,
            series,
            ams,
        } => rpc::DeliveryPackage {
            package: Some(Package::BambuGcode3mf(rpc::BambuGcode3mfPackage {
                printer_model_id,
                printer_model,
                plate: BAMBU_PLATES
                    .iter()
                    .find(|(_, p)| *p == plate)
                    .map_or(0, |(wire, _)| *wire as i32),
                series: match series {
                    BambuSeries::A1 => rpc::BambuSeries::A1,
                    BambuSeries::P1X1 => rpc::BambuSeries::P1X1,
                } as i32,
                ams: ams.map(ams_to_rpc),
            })),
        },
    }
}
impl TryFrom<rpc::PrinterSpecification> for PrinterSpecification {
    type Error = String;
    fn try_from(value: rpc::PrinterSpecification) -> Result<Self, String> {
        if value.components.len() > MAX_MACHINE_COMPONENTS as usize {
            return Err("machine component limit exceeded".into());
        }
        valid(
            Self {
                schema_version: value.schema_version,
                id: value.id,
                revision: value.revision,
                name: value.name,
                coordinate_frame: rpc::PrinterCoordinateFrame::try_from(value.coordinate_frame)
                    .map_err(|e| e.to_string())?
                    .try_into()?,
                build_envelope: required(value.build_envelope, "build envelope")?.try_into()?,
                components: value
                    .components
                    .into_iter()
                    .map(TryInto::try_into)
                    .collect::<Result<_, String>>()?,
                capabilities: required(value.capabilities, "printer capabilities")?.try_into()?,
                nozzle_diameter_mm: value.nozzle_diameter_mm,
                motion_resolution: {
                    let resolution = required(value.motion_resolution, "motion resolution")?;
                    MotionResolution {
                        xy_mm: resolution.xy_mm,
                        z_mm: resolution.z_mm,
                    }
                },
                deposition_limits: required(value.deposition_limits, "deposition limits")?
                    .try_into()?,
                max_print_feed_mm_s: value.max_print_feed_mm_s,
                max_travel_feed_mm_s: value.max_travel_feed_mm_s,
                max_volumetric_flow_mm3_s: value.max_volumetric_flow_mm3_s,
                workflow: required(value.workflow, "job workflow")?.try_into()?,
                bed_exclusions: value
                    .bed_exclusions
                    .into_iter()
                    .map(bed_exclusion_from_rpc)
                    .collect::<Result<_, String>>()?,
            },
            Self::validate,
        )
    }
}
impl TryFrom<PrinterSpecification> for rpc::PrinterSpecification {
    type Error = String;
    fn try_from(value: PrinterSpecification) -> Result<Self, String> {
        value.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            schema_version: value.schema_version,
            id: value.id,
            revision: value.revision,
            name: value.name,
            coordinate_frame: rpc::PrinterCoordinateFrame::try_from(value.coordinate_frame)? as i32,
            build_envelope: Some(value.build_envelope.try_into()?),
            components: value
                .components
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, String>>()?,
            capabilities: Some(value.capabilities.try_into()?),
            nozzle_diameter_mm: value.nozzle_diameter_mm,
            motion_resolution: Some(rpc::MotionResolution {
                xy_mm: value.motion_resolution.xy_mm,
                z_mm: value.motion_resolution.z_mm,
            }),
            deposition_limits: Some(value.deposition_limits.try_into()?),
            max_print_feed_mm_s: value.max_print_feed_mm_s,
            max_travel_feed_mm_s: value.max_travel_feed_mm_s,
            max_volumetric_flow_mm3_s: value.max_volumetric_flow_mm3_s,
            workflow: Some(value.workflow.try_into()?),
            bed_exclusions: value
                .bed_exclusions
                .into_iter()
                .map(bed_exclusion_to_rpc)
                .collect(),
        })
    }
}
pub(super) fn bed_exclusion_from_rpc(x: rpc::BedExclusion) -> Result<BedExclusion, String> {
    let pair = |v: Vec<f64>, what: &str| -> Result<[f64; 2], String> {
        v.try_into()
            .map_err(|_| format!("bed exclusion {what} needs two values"))
    };
    Ok(BedExclusion {
        id: x.id,
        min_xy_mm: pair(x.min_xy_mm, "minimum")?,
        max_xy_mm: pair(x.max_xy_mm, "maximum")?,
        max_material_z_mm: x.max_material_z_mm,
    })
}
pub(super) fn bed_exclusion_to_rpc(x: BedExclusion) -> rpc::BedExclusion {
    rpc::BedExclusion {
        id: x.id,
        min_xy_mm: x.min_xy_mm.to_vec(),
        max_xy_mm: x.max_xy_mm.to_vec(),
        max_material_z_mm: x.max_material_z_mm,
    }
}
impl TryFrom<rpc::DepositionLimits> for DepositionLimits {
    type Error = String;
    fn try_from(value: rpc::DepositionLimits) -> Result<Self, String> {
        valid(
            Self {
                min_bead_width_mm: value.min_bead_width_mm,
                max_bead_width_mm: value.max_bead_width_mm,
                min_bead_height_mm: value.min_bead_height_mm,
                max_bead_height_mm: value.max_bead_height_mm,
            },
            Self::validate,
        )
    }
}
impl TryFrom<DepositionLimits> for rpc::DepositionLimits {
    type Error = String;
    fn try_from(value: DepositionLimits) -> Result<Self, String> {
        value.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            min_bead_width_mm: value.min_bead_width_mm,
            max_bead_width_mm: value.max_bead_width_mm,
            min_bead_height_mm: value.min_bead_height_mm,
            max_bead_height_mm: value.max_bead_height_mm,
        })
    }
}
impl TryFrom<rpc::SparseInfillPolicy> for SparseInfillPolicy {
    type Error = String;
    fn try_from(value: rpc::SparseInfillPolicy) -> Result<Self, String> {
        use rpc::sparse_infill_policy::Policy;
        valid(
            match required(value.policy, "sparse infill policy selection")? {
                Policy::Fine(_) => Self::Fine,
                Policy::Grid(_) => Self::Grid,
                Policy::Gyroid(_) => Self::Gyroid,
                Policy::CrossHatch(_) => Self::CrossHatch,
                Policy::Lightning(_) => Self::Lightning,
                Policy::WebRoof(policy) => Self::WebRoof {
                    roof_spacing_mm: policy.roof_spacing_mm,
                },
                Policy::CombineEligible(policy) => Self::CombineEligible {
                    max_height_mm: policy.max_height_mm,
                },
            },
            Self::validate,
        )
    }
}
impl TryFrom<SparseInfillPolicy> for rpc::SparseInfillPolicy {
    type Error = String;
    fn try_from(value: SparseInfillPolicy) -> Result<Self, String> {
        use rpc::sparse_infill_policy::Policy;
        value.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            policy: Some(match value {
                SparseInfillPolicy::Fine => Policy::Fine(rpc::FineSparseInfill {}),
                SparseInfillPolicy::Grid => Policy::Grid(rpc::GridSparseInfill {}),
                SparseInfillPolicy::Gyroid => Policy::Gyroid(rpc::GyroidSparseInfill {}),
                SparseInfillPolicy::CrossHatch => {
                    Policy::CrossHatch(rpc::CrossHatchSparseInfill {})
                }
                SparseInfillPolicy::Lightning => Policy::Lightning(rpc::LightningSparseInfill {}),
                SparseInfillPolicy::WebRoof { roof_spacing_mm } => {
                    Policy::WebRoof(rpc::WebRoofSparseInfill { roof_spacing_mm })
                }
                SparseInfillPolicy::CombineEligible { max_height_mm } => {
                    Policy::CombineEligible(rpc::CombineEligibleSparseInfill { max_height_mm })
                }
            }),
        })
    }
}
impl TryFrom<rpc::SeamPolicy> for SeamPolicy {
    type Error = String;
    fn try_from(value: rpc::SeamPolicy) -> Result<Self, String> {
        use rpc::seam_policy::Policy;
        valid(
            match required(value.policy, "seam policy selection")? {
                Policy::Nearest(_) => Self::Nearest,
                Policy::PreferredBuildDirection(direction) => Self::PreferredBuildDirection {
                    xy: [direction.x, direction.y],
                },
                Policy::Distributed(_) => Self::Distributed,
                Policy::AlignedCorner(_) => Self::AlignedCorner,
            },
            Self::validate,
        )
    }
}
impl TryFrom<SeamPolicy> for rpc::SeamPolicy {
    type Error = String;
    fn try_from(value: SeamPolicy) -> Result<Self, String> {
        use rpc::seam_policy::Policy;
        value.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            policy: Some(match value {
                SeamPolicy::Nearest => Policy::Nearest(rpc::NearestSeam {}),
                SeamPolicy::Distributed => Policy::Distributed(rpc::DistributedSeam {}),
                SeamPolicy::AlignedCorner => Policy::AlignedCorner(rpc::AlignedCornerSeam {}),
                SeamPolicy::PreferredBuildDirection { xy } => {
                    Policy::PreferredBuildDirection(rpc::PreferredBuildDirectionSeam {
                        x: xy[0],
                        y: xy[1],
                    })
                }
            }),
        })
    }
}
impl TryFrom<rpc::RectilinearAxisPolicy> for RectilinearAxisPolicy {
    type Error = String;
    fn try_from(value: rpc::RectilinearAxisPolicy) -> Result<Self, String> {
        match value {
            rpc::RectilinearAxisPolicy::RectilinearX => Ok(Self::X),
            rpc::RectilinearAxisPolicy::RectilinearY => Ok(Self::Y),
            rpc::RectilinearAxisPolicy::AlternatingXy => Ok(Self::AlternatingXY),
            rpc::RectilinearAxisPolicy::AlternatingYx => Ok(Self::AlternatingYX),
            _ => Err("unsupported rectilinear axis policy".into()),
        }
    }
}
impl TryFrom<RectilinearAxisPolicy> for rpc::RectilinearAxisPolicy {
    type Error = String;
    fn try_from(value: RectilinearAxisPolicy) -> Result<Self, String> {
        Ok(match value {
            RectilinearAxisPolicy::X => Self::RectilinearX,
            RectilinearAxisPolicy::Y => Self::RectilinearY,
            RectilinearAxisPolicy::AlternatingXY => Self::AlternatingXy,
            RectilinearAxisPolicy::AlternatingYX => Self::AlternatingYx,
        })
    }
}
impl TryFrom<rpc::LayerHeightPolicy> for LayerHeightPolicy {
    type Error = String;
    fn try_from(value: rpc::LayerHeightPolicy) -> Result<Self, String> {
        match value {
            rpc::LayerHeightPolicy::Preferred => Ok(Self::Preferred),
            rpc::LayerHeightPolicy::ProtectedMaximum => Ok(Self::ProtectedMaximum),
            rpc::LayerHeightPolicy::Unspecified => Err("unspecified layer-height policy".into()),
        }
    }
}
impl From<LayerHeightPolicy> for rpc::LayerHeightPolicy {
    fn from(value: LayerHeightPolicy) -> Self {
        match value {
            LayerHeightPolicy::Preferred => Self::Preferred,
            LayerHeightPolicy::ProtectedMaximum => Self::ProtectedMaximum,
        }
    }
}
impl TryFrom<rpc::LayerHeightAssessment> for LayerHeightAssessment {
    type Error = String;
    fn try_from(value: rpc::LayerHeightAssessment) -> Result<Self, String> {
        valid(
            Self {
                policy: rpc::LayerHeightPolicy::try_from(value.policy)
                    .map_err(|_| "unknown layer-height policy")?
                    .try_into()?,
                requested_mm: value.requested_mm,
                selected_mm: value.selected_mm,
                reason: match rpc::LayerHeightReason::try_from(value.reason)
                    .map_err(|_| "unknown layer-height reason")?
                {
                    rpc::LayerHeightReason::Requested => LayerHeightReason::Requested,
                    rpc::LayerHeightReason::ProcessMinimum => LayerHeightReason::ProcessMinimum,
                    rpc::LayerHeightReason::ProcessMaximum => LayerHeightReason::ProcessMaximum,
                    rpc::LayerHeightReason::Unspecified => {
                        return Err("unspecified layer-height reason".into());
                    }
                },
                realized_min_mm: value.realized_min_mm,
                realized_max_mm: value.realized_max_mm,
                layer_count: value.layer_count,
                differing_layer_count: value.differing_layer_count,
                first_differing_layer: value.first_differing_layer,
            },
            Self::validate,
        )
    }
}
impl TryFrom<LayerHeightAssessment> for rpc::LayerHeightAssessment {
    type Error = String;
    fn try_from(value: LayerHeightAssessment) -> Result<Self, String> {
        value.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            policy: rpc::LayerHeightPolicy::from(value.policy) as i32,
            requested_mm: value.requested_mm,
            selected_mm: value.selected_mm,
            reason: match value.reason {
                LayerHeightReason::Requested => rpc::LayerHeightReason::Requested,
                LayerHeightReason::ProcessMinimum => rpc::LayerHeightReason::ProcessMinimum,
                LayerHeightReason::ProcessMaximum => rpc::LayerHeightReason::ProcessMaximum,
            } as i32,
            realized_min_mm: value.realized_min_mm,
            realized_max_mm: value.realized_max_mm,
            layer_count: value.layer_count,
            differing_layer_count: value.differing_layer_count,
            first_differing_layer: value.first_differing_layer,
        })
    }
}
impl TryFrom<rpc::PlanarPrintRecipe> for PlanarPrintRecipe {
    type Error = String;
    fn try_from(value: rpc::PlanarPrintRecipe) -> Result<Self, String> {
        valid(
            Self {
                id: value.id,
                revision: value.revision,
                material_id: value.material_id,
                material_revision: value.material_revision,
                filament_diameter_mm: value.filament_diameter_mm,
                layer_height_mm: value.layer_height_mm,
                layer_height_policy: rpc::LayerHeightPolicy::try_from(value.layer_height_policy)
                    .map_err(|_| "unknown layer-height policy")?
                    .try_into()?,
                bead_width_mm: value.bead_width_mm,
                perimeter_count: value.perimeter_count,
                infill_fraction: value.infill_fraction,
                print_speed_mm_s: value.print_speed_mm_s,
                travel_speed_mm_s: value.travel_speed_mm_s,
                flow_multiplier: value.flow_multiplier,
                top_skin_thickness_mm: value.top_skin_thickness_mm,
                bottom_skin_thickness_mm: value.bottom_skin_thickness_mm,
                process: required(value.process, "process policy")?.try_into()?,
                supports: required(value.supports, "support policy")?.try_into()?,
                sparse_infill: required(value.sparse_infill, "sparse infill policy")?.try_into()?,
                seam_policy: required(value.seam_policy, "seam policy")?.try_into()?,
                rectilinear_axis: rpc::RectilinearAxisPolicy::try_from(value.rectilinear_axis)
                    .map_err(|_| "unknown rectilinear axis policy")?
                    .try_into()?,
                top_skin_axis: rpc::RectilinearAxisPolicy::try_from(value.top_skin_axis)
                    .map_err(|_| "unknown top skin axis policy")?
                    .try_into()?,
                role_speeds: value.role_speeds.map(|s| RoleSpeeds {
                    first_layer_mm_s: s.first_layer_mm_s,
                    outer_wall_mm_s: s.outer_wall_mm_s,
                    inner_wall_mm_s: s.inner_wall_mm_s,
                    sparse_infill_mm_s: s.sparse_infill_mm_s,
                    solid_infill_mm_s: s.solid_infill_mm_s,
                    top_skin_mm_s: s.top_skin_mm_s,
                    support_mm_s: s.support_mm_s,
                    bridge_mm_s: s.bridge_mm_s,
                    first_layer_infill_mm_s: s.first_layer_infill_mm_s,
                }),
                first_layer_height_mm: value.first_layer_height_mm,
                skirt: value.skirt.map(|s| SkirtPolicy {
                    loops: s.loops,
                    distance_mm: s.distance_mm,
                    minimum_length_mm: s.minimum_length_mm,
                }),
                brim: value
                    .brim
                    .map(|b| {
                        Ok::<_, String>(BrimPolicy {
                            width_mm: b.width_mm,
                            separation_mm: b.separation_mm,
                            placement: match rpc::BrimPlacement::try_from(b.placement)
                                .map_err(|_| "unknown brim placement")?
                            {
                                rpc::BrimPlacement::Always => BrimPlacement::Always,
                                rpc::BrimPlacement::NarrowTall => BrimPlacement::NarrowTall,
                                rpc::BrimPlacement::AutoCorners => BrimPlacement::AutoCorners,
                                rpc::BrimPlacement::Unspecified => {
                                    return Err("unspecified brim placement".into());
                                }
                            },
                        })
                    })
                    .transpose()?,
                road_tolerances: {
                    let t = required(value.road_tolerances, "road tolerances")?;
                    RoadTolerances {
                        surface_mm: t.surface_mm,
                        structure_mm: t.structure_mm,
                        sparse_mm: t.sparse_mm,
                        support_mm: t.support_mm,
                    }
                },
                priority: print_priority_from_rpc(value.priority)?,
                wall_order: wall_order_from_rpc(value.wall_order)?,
                role_accelerations: value.role_accelerations.map(|a| RoleAccelerations {
                    first_layer_mm_s2: a.first_layer_mm_s2,
                    outer_wall_mm_s2: a.outer_wall_mm_s2,
                    inner_wall_mm_s2: a.inner_wall_mm_s2,
                    sparse_infill_mm_s2: a.sparse_infill_mm_s2,
                    solid_infill_mm_s2: a.solid_infill_mm_s2,
                    top_skin_mm_s2: a.top_skin_mm_s2,
                    support_mm_s2: a.support_mm_s2,
                    bridge_mm_s2: a.bridge_mm_s2,
                    travel_mm_s2: a.travel_mm_s2,
                }),
                top_surface: {
                    let ts = required(value.top_surface, "top surface policy")?;
                    TopSurfacePolicy {
                        monotonic: ts.monotonic,
                        one_wall_top: ts.one_wall_top,
                        ironing: ts.ironing.map(|i| IroningPolicy {
                            flow_fraction: i.flow_fraction,
                            speed_mm_s: i.speed_mm_s,
                            spacing_mm: i.spacing_mm,
                        }),
                        uniform_outer_sheen: ts.uniform_outer_sheen,
                    }
                },
                scarf_seam: match required(
                    required(value.scarf_seam, "scarf seam policy")?.mode,
                    "scarf seam mode",
                )? {
                    rpc::scarf_seam_policy::Mode::Disabled(rpc::ScarfSeamDisabled {}) => {
                        ScarfSeamPolicy::Disabled
                    }
                    rpc::scarf_seam_policy::Mode::SmoothContours(s) => {
                        ScarfSeamPolicy::SmoothContours {
                            length_mm: s.length_mm,
                            start_height_fraction: s.start_height_fraction,
                        }
                    }
                },
                compensation: {
                    let c = required(value.compensation, "dimensional compensation")?;
                    DimensionalCompensation {
                        elephant_foot_mm: c.elephant_foot_mm,
                        hole_compensation_mm: c.hole_compensation_mm,
                        small_hole_max_diameter_mm: c.small_hole_max_diameter_mm,
                        xy_scale_factor: c.xy_scale_factor,
                        z_scale_factor: c.z_scale_factor,
                    }
                },
                face_rules: value
                    .face_rules
                    .into_iter()
                    .map(|rule| -> Result<SemanticFaceRule, String> {
                        let occurrence_id =
                            OccurrenceId::new(rule.occurrence_id).map_err(|e| e.to_string())?;
                        let face_id = crate::geometry::FaceId::parse(&rule.face_id)
                            .map_err(|e| e.to_string())?;
                        let kind = match required(rule.kind, "semantic face rule kind")? {
                            rpc::semantic_face_rule::Kind::CosmeticNoSeam(_) => {
                                FaceRuleKind::CosmeticNoSeam
                            }
                            rpc::semantic_face_rule::Kind::BoreFit(bf) => {
                                let class = match required(bf.kind, "bore fit class")? {
                                    rpc::bore_fit_class::Kind::Clearance(_) => {
                                        BoreFitClass::Clearance
                                    }
                                    rpc::bore_fit_class::Kind::HeatSetInsert(_) => {
                                        BoreFitClass::HeatSetInsert
                                    }
                                    rpc::bore_fit_class::Kind::PressFit(_) => {
                                        BoreFitClass::PressFit
                                    }
                                    rpc::bore_fit_class::Kind::ExactOffset(e) => {
                                        BoreFitClass::ExactOffset {
                                            radial_mm: e.radial_mm,
                                        }
                                    }
                                };
                                FaceRuleKind::BoreFit { class }
                            }
                            rpc::semantic_face_rule::Kind::SupportFree(_) => {
                                FaceRuleKind::SupportFree
                            }
                            rpc::semantic_face_rule::Kind::IronTop(_) => FaceRuleKind::IronTop,
                            rpc::semantic_face_rule::Kind::Reinforce(r) => {
                                FaceRuleKind::Reinforce {
                                    extra_perimeters: r.extra_perimeters,
                                }
                            }
                        };
                        Ok(SemanticFaceRule {
                            occurrence_id,
                            face_id,
                            kind,
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                layer_pauses: value
                    .layer_pauses
                    .into_iter()
                    .map(|lp| -> Result<LayerPause, String> {
                        let kind = match rpc::LayerPauseKind::try_from(lp.kind)
                            .map_err(|_| "unknown layer pause kind".to_string())?
                        {
                            rpc::LayerPauseKind::Pause => LayerPauseKind::Pause,
                            rpc::LayerPauseKind::FilamentChange => LayerPauseKind::FilamentChange,
                            rpc::LayerPauseKind::Unspecified => {
                                return Err("layer pause kind must be specified".to_string());
                            }
                        };
                        Ok(LayerPause {
                            layer_index: lp.layer_index,
                            kind,
                            message: lp.message,
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?,
            },
            Self::validate,
        )
    }
}
impl TryFrom<PlanarPrintRecipe> for rpc::PlanarPrintRecipe {
    type Error = String;
    fn try_from(value: PlanarPrintRecipe) -> Result<Self, String> {
        value.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            id: value.id,
            revision: value.revision,
            material_id: value.material_id,
            material_revision: value.material_revision,
            filament_diameter_mm: value.filament_diameter_mm,
            layer_height_mm: value.layer_height_mm,
            layer_height_policy: rpc::LayerHeightPolicy::from(value.layer_height_policy) as i32,
            bead_width_mm: value.bead_width_mm,
            perimeter_count: value.perimeter_count,
            infill_fraction: value.infill_fraction,
            print_speed_mm_s: value.print_speed_mm_s,
            travel_speed_mm_s: value.travel_speed_mm_s,
            flow_multiplier: value.flow_multiplier,
            top_skin_thickness_mm: value.top_skin_thickness_mm,
            bottom_skin_thickness_mm: value.bottom_skin_thickness_mm,
            process: Some(value.process.try_into()?),
            supports: Some(value.supports.try_into()?),
            sparse_infill: Some(value.sparse_infill.try_into()?),
            seam_policy: Some(value.seam_policy.try_into()?),
            rectilinear_axis: rpc::RectilinearAxisPolicy::try_from(value.rectilinear_axis)? as i32,
            top_skin_axis: rpc::RectilinearAxisPolicy::try_from(value.top_skin_axis)? as i32,
            role_speeds: value.role_speeds.map(|s| rpc::RoleSpeeds {
                first_layer_mm_s: s.first_layer_mm_s,
                outer_wall_mm_s: s.outer_wall_mm_s,
                inner_wall_mm_s: s.inner_wall_mm_s,
                sparse_infill_mm_s: s.sparse_infill_mm_s,
                solid_infill_mm_s: s.solid_infill_mm_s,
                top_skin_mm_s: s.top_skin_mm_s,
                support_mm_s: s.support_mm_s,
                bridge_mm_s: s.bridge_mm_s,
                first_layer_infill_mm_s: s.first_layer_infill_mm_s,
            }),
            first_layer_height_mm: value.first_layer_height_mm,
            skirt: value.skirt.map(|s| rpc::SkirtPolicy {
                loops: s.loops,
                distance_mm: s.distance_mm,
                minimum_length_mm: s.minimum_length_mm,
            }),
            brim: value.brim.map(|b| rpc::BrimPolicy {
                width_mm: b.width_mm,
                separation_mm: b.separation_mm,
                placement: match b.placement {
                    BrimPlacement::Always => rpc::BrimPlacement::Always,
                    BrimPlacement::NarrowTall => rpc::BrimPlacement::NarrowTall,
                    BrimPlacement::AutoCorners => rpc::BrimPlacement::AutoCorners,
                } as i32,
            }),
            road_tolerances: Some(rpc::RoadTolerances {
                surface_mm: value.road_tolerances.surface_mm,
                structure_mm: value.road_tolerances.structure_mm,
                sparse_mm: value.road_tolerances.sparse_mm,
                support_mm: value.road_tolerances.support_mm,
            }),
            priority: print_priority_to_rpc(value.priority),
            wall_order: wall_order_to_rpc(value.wall_order),
            role_accelerations: value.role_accelerations.map(|a| rpc::RoleAccelerations {
                first_layer_mm_s2: a.first_layer_mm_s2,
                outer_wall_mm_s2: a.outer_wall_mm_s2,
                inner_wall_mm_s2: a.inner_wall_mm_s2,
                sparse_infill_mm_s2: a.sparse_infill_mm_s2,
                solid_infill_mm_s2: a.solid_infill_mm_s2,
                top_skin_mm_s2: a.top_skin_mm_s2,
                support_mm_s2: a.support_mm_s2,
                bridge_mm_s2: a.bridge_mm_s2,
                travel_mm_s2: a.travel_mm_s2,
            }),
            top_surface: Some(rpc::TopSurfacePolicy {
                monotonic: value.top_surface.monotonic,
                one_wall_top: value.top_surface.one_wall_top,
                ironing: value.top_surface.ironing.map(|i| rpc::IroningPolicy {
                    flow_fraction: i.flow_fraction,
                    speed_mm_s: i.speed_mm_s,
                    spacing_mm: i.spacing_mm,
                }),
                uniform_outer_sheen: value.top_surface.uniform_outer_sheen,
            }),
            scarf_seam: Some(rpc::ScarfSeamPolicy {
                mode: Some(match value.scarf_seam {
                    ScarfSeamPolicy::Disabled => {
                        rpc::scarf_seam_policy::Mode::Disabled(rpc::ScarfSeamDisabled {})
                    }
                    ScarfSeamPolicy::SmoothContours {
                        length_mm,
                        start_height_fraction,
                    } => rpc::scarf_seam_policy::Mode::SmoothContours(rpc::ScarfSmoothContours {
                        length_mm,
                        start_height_fraction,
                    }),
                }),
            }),
            compensation: Some(rpc::DimensionalCompensation {
                elephant_foot_mm: value.compensation.elephant_foot_mm,
                hole_compensation_mm: value.compensation.hole_compensation_mm,
                small_hole_max_diameter_mm: value.compensation.small_hole_max_diameter_mm,
                xy_scale_factor: value.compensation.xy_scale_factor,
                z_scale_factor: value.compensation.z_scale_factor,
            }),
            face_rules: value
                .face_rules
                .into_iter()
                .map(|rule| rpc::SemanticFaceRule {
                    occurrence_id: rule.occurrence_id.get(),
                    face_id: rule.face_id.as_str().to_string(),
                    kind: Some(match rule.kind {
                        FaceRuleKind::CosmeticNoSeam => {
                            rpc::semantic_face_rule::Kind::CosmeticNoSeam(true)
                        }
                        FaceRuleKind::BoreFit { class } => {
                            rpc::semantic_face_rule::Kind::BoreFit(rpc::BoreFitClass {
                                kind: Some(match class {
                                    BoreFitClass::Clearance => {
                                        rpc::bore_fit_class::Kind::Clearance(true)
                                    }
                                    BoreFitClass::HeatSetInsert => {
                                        rpc::bore_fit_class::Kind::HeatSetInsert(true)
                                    }
                                    BoreFitClass::PressFit => {
                                        rpc::bore_fit_class::Kind::PressFit(true)
                                    }
                                    BoreFitClass::ExactOffset { radial_mm } => {
                                        rpc::bore_fit_class::Kind::ExactOffset(
                                            rpc::BoreFitExactOffset { radial_mm },
                                        )
                                    }
                                }),
                            })
                        }
                        FaceRuleKind::SupportFree => {
                            rpc::semantic_face_rule::Kind::SupportFree(true)
                        }
                        FaceRuleKind::IronTop => rpc::semantic_face_rule::Kind::IronTop(true),
                        FaceRuleKind::Reinforce { extra_perimeters } => {
                            rpc::semantic_face_rule::Kind::Reinforce(rpc::FaceRuleReinforce {
                                extra_perimeters,
                            })
                        }
                    }),
                })
                .collect(),
            layer_pauses: value
                .layer_pauses
                .into_iter()
                .map(|lp| rpc::LayerPause {
                    layer_index: lp.layer_index,
                    kind: match lp.kind {
                        LayerPauseKind::Pause => rpc::LayerPauseKind::Pause as i32,
                        LayerPauseKind::FilamentChange => {
                            rpc::LayerPauseKind::FilamentChange as i32
                        }
                    },
                    message: lp.message,
                })
                .collect(),
        })
    }
}
impl TryFrom<rpc::ManufacturingIntent> for ManufacturingIntent {
    type Error = String;
    fn try_from(value: rpc::ManufacturingIntent) -> Result<Self, String> {
        valid(
            Self {
                material_profile: value.material_profile.map(TryInto::try_into).transpose()?,
                hardware: value
                    .hardware
                    .map(|h| h.try_into().map(Arc::new))
                    .transpose()?,
                printer: required(value.printer, "printer specification")?.try_into()?,
                recipe: required(value.recipe, "planar recipe")?.try_into()?,
            },
            Self::validate,
        )
    }
}
impl TryFrom<ManufacturingIntent> for rpc::ManufacturingIntent {
    type Error = String;
    fn try_from(value: ManufacturingIntent) -> Result<Self, String> {
        value.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            printer: Some(value.printer.try_into()?),
            recipe: Some(value.recipe.try_into()?),
            material_profile: value.material_profile.map(TryInto::try_into).transpose()?,
            hardware: value
                .hardware
                .map(|h| (*h).clone().try_into())
                .transpose()?,
        })
    }
}
impl TryFrom<rpc::NativeFeatureCoverageSummary> for NativeFeatureCoverageSummary {
    type Error = String;
    fn try_from(value: rpc::NativeFeatureCoverageSummary) -> Result<Self, String> {
        valid(
            Self {
                disjoint_source_layer_count: required(
                    value.disjoint_source_layer_count,
                    "disjoint source layer count",
                )?,
                invariant_source_union_layer_count: required(
                    value.invariant_source_union_layer_count,
                    "invariant source union layer count",
                )?,
                native_interface_complex_layer_count: required(
                    value.native_interface_complex_layer_count,
                    "native interface complex layer count",
                )?,
                owned_critical_slab_count: required(
                    value.owned_critical_slab_count,
                    "owned critical slab count",
                )?,
            },
            Self::validate,
        )
    }
}
impl TryFrom<NativeFeatureCoverageSummary> for rpc::NativeFeatureCoverageSummary {
    type Error = String;
    fn try_from(value: NativeFeatureCoverageSummary) -> Result<Self, String> {
        value.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            disjoint_source_layer_count: Some(value.disjoint_source_layer_count),
            invariant_source_union_layer_count: Some(value.invariant_source_union_layer_count),
            native_interface_complex_layer_count: Some(value.native_interface_complex_layer_count),
            owned_critical_slab_count: Some(value.owned_critical_slab_count),
        })
    }
}
impl TryFrom<rpc::NativeGeometryCoverageSummary> for NativeGeometryCoverageSummary {
    type Error = String;
    fn try_from(value: rpc::NativeGeometryCoverageSummary) -> Result<Self, String> {
        valid(
            Self {
                requested_shape_error_mm: value.requested_shape_error_mm,
                achieved_shape_error_mm: value.achieved_shape_error_mm,
                height_merge_mm: value.height_merge_mm,
                height_analysis_count: value.height_analysis_count,
                slab_count: value.slab_count,
                certified_layer_count: value.certified_layer_count,
                event_count: value.event_count,
                geometry_work: value.geometry_work,
                evidence: match rpc::PreflightEvidence::try_from(value.evidence) {
                    Ok(rpc::PreflightEvidence::PreflightCertified) => PreflightEvidence::Certified,
                    Ok(rpc::PreflightEvidence::PreflightTolerant) => PreflightEvidence::Tolerant,
                    _ => {
                        return Err("native geometry coverage must be certified or tolerant".into());
                    }
                },
                source_feature_coverage: required(
                    value.source_feature_coverage,
                    "native source feature coverage",
                )?
                .try_into()?,
                skin_coverage: match rpc::SkinCoverageScope::try_from(value.skin_coverage) {
                    Ok(rpc::SkinCoverageScope::ScheduledMaterialDistance) => {
                        SkinCoverageScope::ScheduledMaterialDistance
                    }
                    _ => return Err("unknown native skin coverage scope".into()),
                },
                support_clearance: match rpc::SupportClearanceScope::try_from(
                    value.support_clearance,
                ) {
                    Ok(rpc::SupportClearanceScope::ContinuousTargetOuterOccupancy) => {
                        SupportClearanceScope::ContinuousTargetOuterOccupancy
                    }
                    _ => return Err("unknown native support clearance scope".into()),
                },
            },
            Self::validate,
        )
    }
}
impl TryFrom<NativeGeometryCoverageSummary> for rpc::NativeGeometryCoverageSummary {
    type Error = String;
    fn try_from(value: NativeGeometryCoverageSummary) -> Result<Self, String> {
        value.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            requested_shape_error_mm: value.requested_shape_error_mm,
            achieved_shape_error_mm: value.achieved_shape_error_mm,
            height_merge_mm: value.height_merge_mm,
            height_analysis_count: value.height_analysis_count,
            slab_count: value.slab_count,
            certified_layer_count: value.certified_layer_count,
            event_count: value.event_count,
            geometry_work: value.geometry_work,
            evidence: match value.evidence {
                PreflightEvidence::Tolerant => rpc::PreflightEvidence::PreflightTolerant,
                _ => rpc::PreflightEvidence::PreflightCertified,
            } as i32,
            source_feature_coverage: Some(value.source_feature_coverage.try_into()?),
            skin_coverage: match value.skin_coverage {
                SkinCoverageScope::ScheduledMaterialDistance => {
                    rpc::SkinCoverageScope::ScheduledMaterialDistance
                }
            } as i32,
            support_clearance: match value.support_clearance {
                SupportClearanceScope::ContinuousTargetOuterOccupancy => {
                    rpc::SupportClearanceScope::ContinuousTargetOuterOccupancy
                }
            } as i32,
        })
    }
}
impl TryFrom<rpc::ProcessRegionResolution> for ProcessRegionResolution {
    type Error = String;
    fn try_from(value: rpc::ProcessRegionResolution) -> Result<Self, String> {
        let provenance = required(value.provenance, "process resolution provenance")?;
        Ok(Self {
            occurrence_id: OccurrenceId::new(value.occurrence_id).map_err(|e| e.to_string())?,
            definition_id: DefinitionId::parse(value.definition_id).map_err(|e| e.to_string())?,
            provenance: crate::process::ProcessProvenance {
                layer_id: crate::process::ProcessLayerId::new(provenance.layer_id)
                    .map_err(|e| e.to_string())?,
                operation_id: crate::process::ProcessOperationId::new(provenance.operation_id)
                    .map_err(|e| e.to_string())?,
            },
            status: match rpc::ProcessRegionStatus::try_from(value.status)
                .map_err(|_| "unknown process region status")?
            {
                rpc::ProcessRegionStatus::Applied => ProcessRegionStatus::Applied,
                rpc::ProcessRegionStatus::NoEligibleInterior => {
                    ProcessRegionStatus::NoEligibleInterior
                }
                rpc::ProcessRegionStatus::NoDensityChange => ProcessRegionStatus::NoDensityChange,
                rpc::ProcessRegionStatus::Unspecified => {
                    return Err("unspecified process region status".into());
                }
            },
        })
    }
}
impl From<ProcessRegionResolution> for rpc::ProcessRegionResolution {
    fn from(value: ProcessRegionResolution) -> Self {
        Self {
            occurrence_id: value.occurrence_id.get(),
            definition_id: value.definition_id.into(),
            provenance: Some(rpc::ProcessProvenance {
                layer_id: value.provenance.layer_id.get(),
                operation_id: value.provenance.operation_id.get(),
            }),
            status: match value.status {
                ProcessRegionStatus::Applied => rpc::ProcessRegionStatus::Applied,
                ProcessRegionStatus::NoEligibleInterior => {
                    rpc::ProcessRegionStatus::NoEligibleInterior
                }
                ProcessRegionStatus::NoDensityChange => rpc::ProcessRegionStatus::NoDensityChange,
            } as i32,
        }
    }
}
impl TryFrom<rpc::ManufacturingSummary> for ManufacturingSummary {
    type Error = String;
    fn try_from(value: rpc::ManufacturingSummary) -> Result<Self, String> {
        if value.process_resolution.len() > MAX_PROCESS_REGIONS {
            return Err("process resolution limit exceeded".into());
        }
        valid(
            Self {
                layer_height: required(value.layer_height, "layer-height assessment")?
                    .try_into()?,
                layers: value.layers,
                routing: value.routing.map(TryInto::try_into).transpose()?,
                paths: value.paths,
                deposition_segments: value.deposition_segments,
                deposited_volume_mm3: value.deposited_volume_mm3,
                filament_length_mm: value.filament_length_mm,
                software_only: value.software_only,
                support_deposition_segments: value.support_deposition_segments,
                support_deposited_volume_mm3: value.support_deposited_volume_mm3,
                support_filament_length_mm: value.support_filament_length_mm,
                adhesion_deposition_segments: value.adhesion_deposition_segments,
                adhesion_filament_length_mm: value.adhesion_filament_length_mm,
                surface_resolution: required(
                    value.surface_resolution,
                    "surface resolution totals",
                )?
                .try_into()?,
                native_geometry: required(value.native_geometry, "native geometry coverage")?
                    .try_into()?,
                process_resolution: value
                    .process_resolution
                    .into_iter()
                    .map(TryInto::try_into)
                    .collect::<Result<_, _>>()?,
            },
            Self::validate,
        )
    }
}
impl TryFrom<ManufacturingSummary> for rpc::ManufacturingSummary {
    type Error = String;
    fn try_from(value: ManufacturingSummary) -> Result<Self, String> {
        value.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            layer_height: Some(value.layer_height.try_into()?),
            layers: value.layers,
            routing: value.routing.map(TryInto::try_into).transpose()?,
            paths: value.paths,
            deposition_segments: value.deposition_segments,
            deposited_volume_mm3: value.deposited_volume_mm3,
            filament_length_mm: value.filament_length_mm,
            software_only: value.software_only,
            support_deposition_segments: value.support_deposition_segments,
            support_deposited_volume_mm3: value.support_deposited_volume_mm3,
            support_filament_length_mm: value.support_filament_length_mm,
            adhesion_deposition_segments: value.adhesion_deposition_segments,
            adhesion_filament_length_mm: value.adhesion_filament_length_mm,
            surface_resolution: Some(value.surface_resolution.try_into()?),
            native_geometry: Some(value.native_geometry.try_into()?),
            process_resolution: value
                .process_resolution
                .into_iter()
                .map(Into::into)
                .collect(),
        })
    }
}
impl TryFrom<rpc::ManufacturingArtifactRecord> for ManufacturingArtifactRecord {
    type Error = String;
    fn try_from(value: rpc::ManufacturingArtifactRecord) -> Result<Self, String> {
        valid(
            Self {
                hash: SourceHash::parse(value.hash).map_err(|e| e.to_string())?,
                input_hash: SourceHash::parse(value.input_hash).map_err(|e| e.to_string())?,
                byte_count: value.byte_count,
                summary: required(value.summary, "manufacturing summary")?.try_into()?,
                program: {
                    let program = required(value.program, "manufacturing program")?;
                    ProgramDescriptor {
                        hash: SourceHash::parse(program.hash).map_err(|e| e.to_string())?,
                        byte_count: program.byte_count,
                    }
                },
            },
            Self::validate,
        )
    }
}
impl TryFrom<ManufacturingArtifactRecord> for rpc::ManufacturingArtifactRecord {
    type Error = String;
    fn try_from(value: ManufacturingArtifactRecord) -> Result<Self, String> {
        value.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            hash: value.hash.into(),
            input_hash: value.input_hash.into(),
            byte_count: value.byte_count,
            summary: Some(value.summary.try_into()?),
            program: Some(rpc::ProgramDescriptor {
                hash: value.program.hash.into(),
                byte_count: value.program.byte_count,
            }),
        })
    }
}
pub(super) fn ams_verification_from_rpc(
    value: rpc::AmsVerification,
) -> Result<AmsVerification, String> {
    let slots = value
        .slots
        .into_iter()
        .map(|s| {
            Ok(AmsSlotAccounting {
                slot: u8::try_from(s.slot).map_err(|_| "AMS slot index exceeds u8".to_string())?,
                model_filament_length_mm: s.model_filament_length_mm,
                support_filament_length_mm: s.support_filament_length_mm,
                adhesion_filament_length_mm: s.adhesion_filament_length_mm,
                priming_filament_length_mm: s.priming_filament_length_mm,
                flush_filament_length_mm: s.flush_filament_length_mm,
                tower_filament_length_mm: s.tower_filament_length_mm,
                used_for_object: s.used_for_object,
                used_for_support: s.used_for_support,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    let sequence = value
        .sequence
        .into_iter()
        .map(|s| u8::try_from(s).map_err(|_| "AMS sequence slot exceeds u8".to_string()))
        .collect::<Result<Vec<_>, String>>()?;
    let ams = AmsVerification {
        slots,
        change_count: value.change_count,
        sequence,
        tower_deposition_segments: value.tower_deposition_segments,
        tower_travel_segments: value.tower_travel_segments,
        tower_layers: value.tower_layers,
        total_flush_filament_length_mm: value.total_flush_filament_length_mm,
        total_tower_filament_length_mm: value.total_tower_filament_length_mm,
    };
    ams.validate().map_err(|e| e.to_string())?;
    Ok(ams)
}
pub(super) fn ams_verification_to_rpc(value: AmsVerification) -> rpc::AmsVerification {
    rpc::AmsVerification {
        slots: value
            .slots
            .into_iter()
            .map(|s| rpc::AmsSlotAccounting {
                slot: u32::from(s.slot),
                model_filament_length_mm: s.model_filament_length_mm,
                support_filament_length_mm: s.support_filament_length_mm,
                adhesion_filament_length_mm: s.adhesion_filament_length_mm,
                priming_filament_length_mm: s.priming_filament_length_mm,
                flush_filament_length_mm: s.flush_filament_length_mm,
                tower_filament_length_mm: s.tower_filament_length_mm,
                used_for_object: s.used_for_object,
                used_for_support: s.used_for_support,
            })
            .collect(),
        change_count: value.change_count,
        sequence: value.sequence.into_iter().map(u32::from).collect(),
        tower_deposition_segments: value.tower_deposition_segments,
        tower_travel_segments: value.tower_travel_segments,
        tower_layers: value.tower_layers,
        total_flush_filament_length_mm: value.total_flush_filament_length_mm,
        total_tower_filament_length_mm: value.total_tower_filament_length_mm,
    }
}
impl TryFrom<rpc::VerificationReport> for VerificationReport {
    type Error = String;
    fn try_from(value: rpc::VerificationReport) -> Result<Self, String> {
        valid(
            Self {
                job_time: value.job_time.map(TryInto::try_into).transpose()?,
                layer_height: required(value.layer_height, "layer-height assessment")?
                    .try_into()?,
                verified: value.verified,
                routing: value.routing.map(TryInto::try_into).transpose()?,
                coverage: value.coverage,
                limitations: value.limitations,
                deposition_segments: value.deposition_segments,
                travel_segments: value.travel_segments,
                deposited_volume_mm3: value.deposited_volume_mm3,
                filament_length_mm: value.filament_length_mm,
                max_position_error_mm: value.max_position_error_mm,
                max_extrusion_error_mm: value.max_extrusion_error_mm,
                lifecycle_motion_count: value.lifecycle_motion_count,
                priming_filament_length_mm: value.priming_filament_length_mm,
                support_deposition_segments: value.support_deposition_segments,
                support_deposited_volume_mm3: value.support_deposited_volume_mm3,
                support_filament_length_mm: value.support_filament_length_mm,
                adhesion_deposition_segments: value.adhesion_deposition_segments,
                adhesion_filament_length_mm: value.adhesion_filament_length_mm,
                retraction_count: value.retraction_count,
                retracted_filament_mm: value.retracted_filament_mm,
                flow_limited_segments: value.flow_limited_segments,
                cooling_slowed_layers: value.cooling_slowed_layers,
                minimum_cooling_scale: value.minimum_cooling_scale,
                estimated_seconds: value.estimated_seconds,
                ams: value.ams.map(ams_verification_from_rpc).transpose()?,
            },
            Self::validate,
        )
    }
}
impl TryFrom<VerificationReport> for rpc::VerificationReport {
    type Error = String;
    fn try_from(value: VerificationReport) -> Result<Self, String> {
        value.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            job_time: value.job_time.map(TryInto::try_into).transpose()?,
            layer_height: Some(value.layer_height.try_into()?),
            verified: value.verified,
            routing: value.routing.map(TryInto::try_into).transpose()?,
            coverage: value.coverage,
            limitations: value.limitations,
            deposition_segments: value.deposition_segments,
            travel_segments: value.travel_segments,
            deposited_volume_mm3: value.deposited_volume_mm3,
            filament_length_mm: value.filament_length_mm,
            max_position_error_mm: value.max_position_error_mm,
            max_extrusion_error_mm: value.max_extrusion_error_mm,
            lifecycle_motion_count: value.lifecycle_motion_count,
            priming_filament_length_mm: value.priming_filament_length_mm,
            support_deposition_segments: value.support_deposition_segments,
            support_deposited_volume_mm3: value.support_deposited_volume_mm3,
            support_filament_length_mm: value.support_filament_length_mm,
            adhesion_deposition_segments: value.adhesion_deposition_segments,
            adhesion_filament_length_mm: value.adhesion_filament_length_mm,
            retraction_count: value.retraction_count,
            retracted_filament_mm: value.retracted_filament_mm,
            flow_limited_segments: value.flow_limited_segments,
            cooling_slowed_layers: value.cooling_slowed_layers,
            minimum_cooling_scale: value.minimum_cooling_scale,
            estimated_seconds: value.estimated_seconds,
            ams: value.ams.map(ams_verification_to_rpc),
        })
    }
}

/// Match the immutable ByteStream descriptor to the domain bundle record.
pub fn validate_resource(
    record: &ManufacturingArtifactRecord,
    resource: &rpc::Artifact,
) -> Result<(), String> {
    record.validate().map_err(|e| e.to_string())?;
    super::validate_artifact(resource, MAX_MANUFACTURING_BUNDLE_BYTES as u64)?;
    if resource.sha256 != record.hash.as_str()
        || resource.size_bytes != u64::from(record.byte_count)
        || resource.media_type != "application/x-spiling-manufacturing-bundle"
    {
        return Err("manufacturing descriptor disagrees with artifact record".into());
    }
    Ok(())
}

impl TryFrom<ManufacturingResponse> for rpc::ManufacturingReply {
    type Error = String;
    fn try_from(value: ManufacturingResponse) -> Result<Self, String> {
        if let ManufacturingResponse::MaterialReview { report } = value {
            return Ok(Self {
                result: Some(rpc::manufacturing_reply::Result::MaterialReview(
                    report.try_into()?,
                )),
            });
        }
        let ManufacturingResponse::Status {
            interior_opportunity,
            info,
            context_hash,
            intent,
            artifact,
            resource,
        } = value
        else {
            return Err(
                "short manufacturing replies require Status or MaterialReview; failures use canonical Status"
                    .into(),
            );
        };
        let resource = resource
            .map(|v| super::artifact_from_view(v, MAX_MANUFACTURING_BUNDLE_BYTES as u64))
            .transpose()?;
        match (&artifact, &resource) {
            (Some(record), Some(resource)) => validate_resource(record, resource)?,
            (None, None) => {}
            _ => {
                return Err(
                    "manufacturing artifact and descriptor must be present together".into(),
                );
            }
        }
        Ok(Self {
            result: Some(rpc::manufacturing_reply::Result::Status(
                rpc::ManufacturingStatus {
                    interior_opportunity: interior_opportunity
                        .map(TryInto::try_into)
                        .transpose()?,
                    context_hash: context_hash.as_str().into(),
                    info: Some(info.try_into()?),
                    intent: intent
                        .map(|v| rpc::ManufacturingIntent::try_from(Arc::unwrap_or_clone(v)))
                        .transpose()?,
                    artifact: artifact.map(TryInto::try_into).transpose()?,
                    resource,
                },
            )),
        })
    }
}
impl TryFrom<rpc::ManufacturingReply> for ManufacturingResponse {
    type Error = String;
    fn try_from(value: rpc::ManufacturingReply) -> Result<Self, String> {
        let status = match required(value.result, "manufacturing result")? {
            rpc::manufacturing_reply::Result::MaterialReview(report) => {
                return Ok(Self::MaterialReview {
                    report: report.try_into()?,
                });
            }
            rpc::manufacturing_reply::Result::Status(status) => status,
            rpc::manufacturing_reply::Result::Staged(_) => {
                return Err("staged manufacturing reply was not resolved".into());
            }
        };
        let artifact: Option<ManufacturingArtifactRecord> =
            status.artifact.map(TryInto::try_into).transpose()?;
        match (&artifact, &status.resource) {
            (Some(record), Some(resource)) => validate_resource(record, resource)?,
            (None, None) => {}
            _ => {
                return Err(
                    "manufacturing artifact and descriptor must be present together".into(),
                );
            }
        }
        Ok(Self::Status {
            interior_opportunity: status
                .interior_opportunity
                .map(TryInto::try_into)
                .transpose()?,
            info: required(status.info, "project info")?.try_into()?,
            context_hash: SourceHash::parse(status.context_hash)
                .map_err(|error| error.to_string())?,
            intent: status
                .intent
                .map(|v| v.try_into().map(Arc::new))
                .transpose()?,
            artifact,
            resource: status
                .resource
                .map(|v| super::artifact_to_view(v, MAX_MANUFACTURING_BUNDLE_BYTES as u64))
                .transpose()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::SessionId;

    fn intent() -> ManufacturingIntent {
        decode_intent(include_bytes!(
            "../../../../fixtures/manufacturing/solid-fill.intent.json"
        ))
        .unwrap()
    }
    #[test]
    fn gyroid_policy_round_trips_as_a_typed_protobuf_selection() {
        let wire = rpc::SparseInfillPolicy::try_from(SparseInfillPolicy::Gyroid).unwrap();
        assert!(matches!(
            wire.policy,
            Some(rpc::sparse_infill_policy::Policy::Gyroid(_))
        ));
        assert_eq!(
            SparseInfillPolicy::try_from(wire).unwrap(),
            SparseInfillPolicy::Gyroid
        );
    }

    #[test]
    fn h1_wire_requires_limits_and_explicit_sparse_policy() {
        use prost::Message;
        let wire = rpc::ManufacturingIntent::try_from(intent()).unwrap();
        let mut missing = wire.clone();
        missing.printer.as_mut().unwrap().deposition_limits = None;
        assert!(ManufacturingIntent::try_from(missing).is_err());
        for policy in [
            None,
            Some(rpc::SparseInfillPolicy { policy: None }),
            Some(rpc::SparseInfillPolicy::decode([0x7a, 0x00].as_slice()).unwrap()),
        ] {
            let mut missing = wire.clone();
            missing.recipe.as_mut().unwrap().sparse_infill = policy;
            assert!(ManufacturingIntent::try_from(missing).is_err());
        }
        for max_height_mm in [0.0, -0.1, f64::NAN, f64::INFINITY] {
            let policy = SparseInfillPolicy::CombineEligible { max_height_mm };
            assert!(rpc::SparseInfillPolicy::try_from(policy).is_err());
            let mut invalid = wire.clone();
            invalid.recipe.as_mut().unwrap().sparse_infill = Some(rpc::SparseInfillPolicy {
                policy: Some(rpc::sparse_infill_policy::Policy::CombineEligible(
                    rpc::CombineEligibleSparseInfill { max_height_mm },
                )),
            });
            assert!(ManufacturingIntent::try_from(invalid).is_err());
        }
        let mut invalid = wire.clone();
        invalid
            .printer
            .as_mut()
            .unwrap()
            .deposition_limits
            .as_mut()
            .unwrap()
            .min_bead_width_mm = 0.5;
        assert!(ManufacturingIntent::try_from(invalid).is_err());
        let mut invalid = wire.clone();
        invalid
            .printer
            .as_mut()
            .unwrap()
            .deposition_limits
            .as_mut()
            .unwrap()
            .max_bead_height_mm = 0.1;
        assert!(ManufacturingIntent::try_from(invalid).is_err());
        for policy in [
            SparseInfillPolicy::Fine,
            SparseInfillPolicy::Grid,
            SparseInfillPolicy::web_roof(),
            SparseInfillPolicy::WebRoof {
                roof_spacing_mm: Some(1.5),
            },
            SparseInfillPolicy::CombineEligible { max_height_mm: 0.3 },
        ] {
            let mut value = intent();
            value.recipe.sparse_infill = policy;
            if matches!(policy, SparseInfillPolicy::WebRoof { .. }) {
                value.recipe.infill_fraction = 0.1;
            }
            let encoded = rpc::ManufacturingIntent::try_from(value.clone()).unwrap();
            assert_eq!(ManufacturingIntent::try_from(encoded).unwrap(), value);
        }
    }

    #[test]
    fn consumed_recipe_wire_rejects_missing_unknown_and_invalid_policies() {
        use prost::Message;
        let wire = rpc::ManufacturingIntent::try_from(intent()).unwrap();
        for policy in [0, -1, i32::MAX] {
            let mut invalid = wire.clone();
            invalid.recipe.as_mut().unwrap().layer_height_policy = policy;
            assert!(ManufacturingIntent::try_from(invalid).is_err());
        }
        for seam_policy in [
            None,
            Some(rpc::SeamPolicy { policy: None }),
            // Unknown oneof arm is discarded by Prost, never a nearest-policy default.
            Some(rpc::SeamPolicy::decode([0x4A, 0x00].as_slice()).unwrap()),
        ] {
            let mut missing = wire.clone();
            missing.recipe.as_mut().unwrap().seam_policy = seam_policy;
            assert!(ManufacturingIntent::try_from(missing).is_err());
        }
        for rectilinear_axis in [0, -1, i32::MAX] {
            let mut invalid = wire.clone();
            invalid.recipe.as_mut().unwrap().rectilinear_axis = rectilinear_axis;
            assert!(ManufacturingIntent::try_from(invalid).is_err());
            let mut invalid = wire.clone();
            invalid.recipe.as_mut().unwrap().top_skin_axis = rectilinear_axis;
            assert!(ManufacturingIntent::try_from(invalid).is_err());
        }
        for xy in [
            [0.0, 0.0],
            [2.0, 0.0],
            [f64::NAN, 1.0],
            [1.0, f64::INFINITY],
            [f64::NEG_INFINITY, 0.0],
            [f64::MAX, f64::MAX],
        ] {
            let mut invalid = wire.clone();
            invalid.recipe.as_mut().unwrap().seam_policy = Some(rpc::SeamPolicy {
                policy: Some(rpc::seam_policy::Policy::PreferredBuildDirection(
                    rpc::PreferredBuildDirectionSeam { x: xy[0], y: xy[1] },
                )),
            });
            assert!(ManufacturingIntent::try_from(invalid).is_err(), "{xy:?}");
            let mut invalid = intent();
            invalid.recipe.seam_policy = SeamPolicy::PreferredBuildDirection { xy };
            assert!(
                rpc::ManufacturingIntent::try_from(invalid).is_err(),
                "{xy:?}"
            );
        }
    }

    #[test]
    fn preflight_request_report_and_operation_round_trip_are_checked() {
        let session = SessionId::new();
        let command = ManufacturingCommand::Preflight {
            layout_id: crate::project::PrintLayoutId::new(),
            session_id: session,
            base_revision: ProjectRevision(7),
        };
        let ManufacturingCall::Preflight(request) =
            manufacturing_call(command.clone(), "").unwrap()
        else {
            panic!("wrong preflight dispatch");
        };
        assert_eq!(
            ManufacturingCommand::try_from(request.clone()).unwrap(),
            command
        );
        let mut invalid = request;
        invalid.request_id = "not-a-uuid".into();
        assert!(ManufacturingCommand::try_from(invalid).is_err());
        let report = PreflightReport {
            input_revision: ProjectRevision(7), disposition: PreflightDisposition::Admitted, software_only: true,
            checks: vec![PreflightCheck {
                code: "compile_analysis_required".into(), severity: PreflightSeverity::Info,
                evidence: PreflightEvidence::NotEvaluated, required: false,
                message: "Native layer/support/bridge/offset analysis occurs during Compile; physical qualification absent".into(),
                occurrence_id: Some(crate::geometry::OccurrenceId::new(1).unwrap()),
                face_id: Some(crate::geometry::FaceId::from_step_entity(9007199254740993).unwrap()),
            }],
        };
        let wire = rpc::PreflightReport::try_from(report.clone()).unwrap();
        assert_eq!(PreflightReport::try_from(wire.clone()).unwrap(), report);
        let result = crate::geometry::JobResult::ManufacturingPreflight { report };
        assert_eq!(
            crate::geometry::JobResult::try_from(
                rpc::NativeOperationResult::try_from(result.clone()).unwrap()
            )
            .unwrap(),
            result
        );
        for severity in [0, i32::MAX] {
            let mut invalid = wire.clone();
            invalid.checks[0].severity = severity;
            assert!(PreflightReport::try_from(invalid).is_err());
        }
        for invalid_value in [0, -1, i32::MAX] {
            let mut invalid = wire.clone();
            invalid.disposition = invalid_value;
            assert!(PreflightReport::try_from(invalid).is_err());
            let mut invalid = wire.clone();
            invalid.checks[0].evidence = invalid_value;
            assert!(PreflightReport::try_from(invalid).is_err());
        }
        let mut missing = wire.clone();
        missing.checks[0].required = None;
        assert!(PreflightReport::try_from(missing).is_err());
        let mut unresolved = wire.clone();
        unresolved.checks[0].required = Some(true);
        assert!(PreflightReport::try_from(unresolved.clone()).is_err());
        unresolved.disposition = rpc::PreflightDisposition::PreflightUnresolved as i32;
        let mut domain = PreflightReport::try_from(unresolved.clone()).unwrap();
        domain.disposition = PreflightDisposition::Admitted;
        assert!(rpc::PreflightReport::try_from(domain).is_err());
        for evidence in [
            rpc::PreflightEvidence::PreflightNotEvaluated,
            rpc::PreflightEvidence::PreflightIndeterminate,
            rpc::PreflightEvidence::PreflightCertified,
            rpc::PreflightEvidence::PreflightUnsupported,
            rpc::PreflightEvidence::PreflightFailed,
        ] {
            let disposition = match evidence {
                rpc::PreflightEvidence::PreflightCertified => {
                    rpc::PreflightDisposition::PreflightAdmitted
                }
                rpc::PreflightEvidence::PreflightUnsupported
                | rpc::PreflightEvidence::PreflightFailed => {
                    rpc::PreflightDisposition::PreflightRefused
                }
                _ => rpc::PreflightDisposition::PreflightUnresolved,
            };
            let mut checked = unresolved.clone();
            checked.disposition = disposition as i32;
            checked.checks[0].evidence = evidence as i32;
            let domain = PreflightReport::try_from(checked.clone()).unwrap();
            assert_eq!(rpc::PreflightReport::try_from(domain).unwrap(), checked);
        }
        let mut invalid = wire.clone();
        invalid.checks[0].occurrence_id = Some(0);
        assert!(PreflightReport::try_from(invalid).is_err());
        let mut invalid = wire.clone();
        invalid.checks[0].face_id = Some("step:01".into());
        assert!(PreflightReport::try_from(invalid).is_err());
        let mut invalid = wire;
        invalid.software_only = false;
        assert!(PreflightReport::try_from(invalid).is_err());
    }

    #[test]
    fn intent_round_trip_reapplies_domain_admission() {
        let domain = intent();
        let wire = rpc::ManufacturingIntent::try_from(domain.clone()).unwrap();
        assert_eq!(ManufacturingIntent::try_from(wire.clone()).unwrap(), domain);
        for value in [0.0, -0.001, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut invalid = wire.clone();
            invalid.recipe.as_mut().unwrap().bead_width_mm = value;
            assert!(ManufacturingIntent::try_from(invalid).is_err());
            let mut invalid = domain.clone();
            invalid.recipe.bead_width_mm = value;
            assert!(rpc::ManufacturingIntent::try_from(invalid).is_err());
        }
        let mut missing = wire.clone();
        missing.recipe.as_mut().unwrap().process = None;
        assert!(ManufacturingIntent::try_from(missing).is_err());
        let mut missing = wire.clone();
        missing.recipe.as_mut().unwrap().supports = None;
        assert!(ManufacturingIntent::try_from(missing).is_err());
        let mut invalid_pwm = wire.clone();
        invalid_pwm
            .recipe
            .as_mut()
            .unwrap()
            .process
            .as_mut()
            .unwrap()
            .bridge_fan_pwm = 256;
        assert!(ManufacturingIntent::try_from(invalid_pwm).is_err());
        let mut invalid = wire.clone();
        invalid.recipe.as_mut().unwrap().flow_multiplier = f64::NAN;
        assert!(ManufacturingIntent::try_from(invalid).is_err());
        let mut invalid = wire.clone();
        invalid.printer.as_mut().unwrap().coordinate_frame = 0;
        assert!(ManufacturingIntent::try_from(invalid).is_err());
        let mut invalid = wire.clone();
        invalid
            .printer
            .as_mut()
            .unwrap()
            .capabilities
            .as_mut()
            .unwrap()
            .motion_space = i32::MAX;
        assert!(ManufacturingIntent::try_from(invalid).is_err());
        let mut invalid = wire.clone();
        invalid.printer.as_mut().unwrap().components =
            vec![rpc::MachineComponent::default(); MAX_MACHINE_COMPONENTS as usize + 1];
        assert!(ManufacturingIntent::try_from(invalid).is_err());
        let mut hollow = wire.clone();
        hollow.recipe.as_mut().unwrap().infill_fraction = 0.0;
        let hollow = ManufacturingIntent::try_from(hollow).unwrap();
        assert_eq!(hollow.recipe.infill_fraction, 0.0);
        let hollow_wire: rpc::ManufacturingIntent = hollow.clone().try_into().unwrap();
        assert_eq!(ManufacturingIntent::try_from(hollow_wire).unwrap(), hollow);
        let mut invalid = wire;
        invalid.recipe.as_mut().unwrap().infill_fraction = -0.01;
        assert!(ManufacturingIntent::try_from(invalid).is_err());
    }

    #[test]
    fn typed_dispatch_preserves_project_revision_and_request_id() {
        let session_id = SessionId::new();
        let command = ManufacturingCommand::SetIntent {
            layout_id: crate::project::PrintLayoutId::new(),
            session_id: session_id.clone(),
            base_revision: ProjectRevision(17),
            intent: Arc::new(intent()),
        };
        let ManufacturingCall::Execute(request) = manufacturing_call(command.clone(), "").unwrap()
        else {
            panic!("wrong RPC")
        };
        assert_eq!(ManufacturingCommand::try_from(request).unwrap(), command);
        let command = ManufacturingCommand::Inspect {
            layout_id: crate::project::PrintLayoutId::new(),
            session_id,
            base_revision: ProjectRevision(19),
            output: VerificationOutput::ReportOnly,
        };
        let request_id = "3d21ddeb-0e96-4c9e-a2e2-7f37642366f1";
        let ManufacturingCall::Verify(request) =
            manufacturing_call(command.clone(), request_id).unwrap()
        else {
            panic!("wrong RPC")
        };
        assert_eq!(request.request_id, request_id);
        assert_eq!(
            ManufacturingCommand::try_from(request.clone()).unwrap(),
            command
        );
        let mut invalid = request;
        invalid.parent = "sessions/not-a-session".into();
        assert!(ManufacturingCommand::try_from(invalid).is_err());
        assert!(manufacturing_call(command, "invalid").is_err());
        assert!(
            ManufacturingCommand::try_from(rpc::ManufacturingRequest {
                layout_id: crate::project::PrintLayoutId::new().as_str().into(),
                parent: "sessions/not-a-session".into(),
                command: None
            })
            .is_err()
        );
    }

    #[test]
    fn artifact_descriptors_and_summaries_are_checked() {
        let record = ManufacturingArtifactRecord {
            hash: SourceHash::from_bytes(b"bundle"),
            input_hash: SourceHash::from_bytes(b"input"),
            byte_count: 6,
            program: crate::manufacturing::ProgramDescriptor {
                hash: SourceHash::from_bytes(b"program"),
                byte_count: 7,
            },
            summary: ManufacturingSummary {
                layer_height: crate::manufacturing::LayerHeightAssessment {
                    policy: crate::manufacturing::LayerHeightPolicy::ProtectedMaximum,
                    requested_mm: 0.2,
                    selected_mm: 0.2,
                    reason: crate::manufacturing::LayerHeightReason::Requested,
                    realized_min_mm: 0.2,
                    realized_max_mm: 0.2,
                    layer_count: 1,
                    differing_layer_count: 0,
                    first_differing_layer: None,
                },
                layers: 1,
                routing: None,
                process_resolution: vec![],
                paths: 1,
                deposition_segments: 2,
                deposited_volume_mm3: 1.0,
                filament_length_mm: 1.0,
                software_only: true,
                support_deposition_segments: 0,
                support_deposited_volume_mm3: 0.0,
                support_filament_length_mm: 0.0,
                adhesion_deposition_segments: 0,
                adhesion_filament_length_mm: 0.0,
                surface_resolution: SurfaceResolutionTotals::empty(),
                native_geometry: NativeGeometryCoverageSummary {
                    requested_shape_error_mm: 0.02,
                    achieved_shape_error_mm: 0.001,
                    height_merge_mm: 0.0025,
                    height_analysis_count: 1,
                    slab_count: 1,
                    certified_layer_count: 1,
                    event_count: 0,
                    geometry_work: 1,
                    evidence: PreflightEvidence::Certified,
                    source_feature_coverage: NativeFeatureCoverageSummary {
                        disjoint_source_layer_count: 1,
                        invariant_source_union_layer_count: 0,
                        native_interface_complex_layer_count: 0,
                        owned_critical_slab_count: 0,
                    },
                    skin_coverage: SkinCoverageScope::ScheduledMaterialDistance,
                    support_clearance: SupportClearanceScope::ContinuousTargetOuterOccupancy,
                },
            },
        };
        let wire = rpc::ManufacturingArtifactRecord::try_from(record.clone()).unwrap();
        assert_eq!(
            ManufacturingArtifactRecord::try_from(wire.clone()).unwrap(),
            record
        );
        let mut invalid = wire.clone();
        invalid.hash = "not-sha256".into();
        assert!(ManufacturingArtifactRecord::try_from(invalid).is_err());
        let mut missing = wire.clone();
        missing.summary.as_mut().unwrap().native_geometry = None;
        assert!(ManufacturingArtifactRecord::try_from(missing).is_err());
        let coverage = *wire
            .summary
            .as_ref()
            .unwrap()
            .native_geometry
            .as_ref()
            .unwrap();
        for (disjoint, invariant, interface) in [(3, 0, 0), (0, 3, 0), (0, 0, 3), (1, 1, 1)] {
            let mut expected = record.summary.native_geometry.clone();
            expected.certified_layer_count = 3;
            expected.slab_count = 3;
            expected.source_feature_coverage = NativeFeatureCoverageSummary {
                disjoint_source_layer_count: disjoint,
                invariant_source_union_layer_count: invariant,
                native_interface_complex_layer_count: interface,
                owned_critical_slab_count: 1,
            };
            let encoded = rpc::NativeGeometryCoverageSummary::try_from(expected.clone()).unwrap();
            assert_eq!(
                NativeGeometryCoverageSummary::try_from(encoded).unwrap(),
                expected
            );
        }
        let mut missing = coverage;
        missing.source_feature_coverage = None;
        assert!(NativeGeometryCoverageSummary::try_from(missing).is_err());
        for field in 0..4 {
            let mut missing = coverage;
            let feature = missing.source_feature_coverage.as_mut().unwrap();
            match field {
                0 => feature.disjoint_source_layer_count = None,
                1 => feature.invariant_source_union_layer_count = None,
                2 => feature.native_interface_complex_layer_count = None,
                _ => feature.owned_critical_slab_count = None,
            }
            assert!(NativeGeometryCoverageSummary::try_from(missing).is_err());
        }
        for (disjoint, invariant, interface, endpoints) in [
            (0, 0, 0, 0),
            (1, 1, 0, 0),
            (1, 0, 1, 0),
            (1, 0, 0, 2),
            (u32::MAX, 0, 1, 0),
        ] {
            let mut invalid = coverage;
            invalid.source_feature_coverage = Some(rpc::NativeFeatureCoverageSummary {
                disjoint_source_layer_count: Some(disjoint),
                invariant_source_union_layer_count: Some(invariant),
                native_interface_complex_layer_count: Some(interface),
                owned_critical_slab_count: Some(endpoints),
            });
            assert!(NativeGeometryCoverageSummary::try_from(invalid).is_err());
            let mut invalid = record.summary.native_geometry.clone();
            invalid.source_feature_coverage = NativeFeatureCoverageSummary {
                disjoint_source_layer_count: disjoint,
                invariant_source_union_layer_count: invariant,
                native_interface_complex_layer_count: interface,
                owned_critical_slab_count: endpoints,
            };
            assert!(rpc::NativeGeometryCoverageSummary::try_from(invalid).is_err());
        }
        for value in [0, -1, i32::MAX] {
            let mut invalid = coverage;
            invalid.evidence = value;
            assert!(NativeGeometryCoverageSummary::try_from(invalid).is_err());
            let mut invalid = coverage;
            invalid.skin_coverage = value;
            assert!(NativeGeometryCoverageSummary::try_from(invalid).is_err());
            let mut invalid = coverage;
            invalid.support_clearance = value;
            assert!(NativeGeometryCoverageSummary::try_from(invalid).is_err());
        }
        for evidence in [
            rpc::PreflightEvidence::PreflightNotEvaluated,
            rpc::PreflightEvidence::PreflightUnsupported,
            rpc::PreflightEvidence::PreflightIndeterminate,
            rpc::PreflightEvidence::PreflightFailed,
        ] {
            let mut invalid = coverage;
            invalid.evidence = evidence as i32;
            assert!(NativeGeometryCoverageSummary::try_from(invalid).is_err());
        }
        for achieved in [-0.001, 0.021, f64::NAN, f64::INFINITY] {
            let mut invalid = coverage;
            invalid.achieved_shape_error_mm = achieved;
            assert!(NativeGeometryCoverageSummary::try_from(invalid).is_err());
        }
        let mut invalid = wire;
        invalid.summary.as_mut().unwrap().software_only = false;
        assert!(ManufacturingArtifactRecord::try_from(invalid).is_err());
        let descriptor = rpc::Artifact {
            name: format!("artifacts/{}", record.hash.as_str()),
            size_bytes: 6,
            sha256: record.hash.as_str().to_owned(),
            media_type: "application/x-spiling-manufacturing-bundle".into(),
        };
        validate_resource(&record, &descriptor).unwrap();
        let mut wrong_class = descriptor.clone();
        wrong_class.media_type = "application/json".into();
        assert!(validate_resource(&record, &wrong_class).is_err());
        let mut invalid = descriptor;
        invalid.size_bytes += 1;
        assert!(validate_resource(&record, &invalid).is_err());
    }

    #[test]
    fn reports_reject_unbounded_descriptions_and_nonfinite_measurements() {
        let report = VerificationReport {
            job_time: None,
            layer_height: crate::manufacturing::LayerHeightAssessment {
                policy: crate::manufacturing::LayerHeightPolicy::ProtectedMaximum,
                requested_mm: 0.2,
                selected_mm: 0.2,
                reason: crate::manufacturing::LayerHeightReason::Requested,
                realized_min_mm: 0.2,
                realized_max_mm: 0.2,
                layer_count: 1,
                differing_layer_count: 0,
                first_differing_layer: None,
            },
            verified: true,
            routing: None,
            coverage: vec!["software replay".into()],
            limitations: vec!["not machine ready".into()],
            deposition_segments: 2,
            travel_segments: 1,
            deposited_volume_mm3: 1.0,
            filament_length_mm: 1.0,
            max_position_error_mm: 0.0,
            max_extrusion_error_mm: 0.0,
            lifecycle_motion_count: 0,
            priming_filament_length_mm: 0.0,
            support_deposition_segments: 0,
            support_deposited_volume_mm3: 0.0,
            support_filament_length_mm: 0.0,
            adhesion_deposition_segments: 0,
            adhesion_filament_length_mm: 0.0,
            retraction_count: 0,
            retracted_filament_mm: 0.0,
            flow_limited_segments: 0,
            cooling_slowed_layers: 0,
            minimum_cooling_scale: 1.0,
            estimated_seconds: None,
            ams: None,
        };
        let wire = rpc::VerificationReport::try_from(report.clone()).unwrap();
        assert_eq!(VerificationReport::try_from(wire.clone()).unwrap(), report);
        let mut invalid = wire.clone();
        invalid.coverage = vec!["coverage".into(); 65];
        assert!(VerificationReport::try_from(invalid).is_err());
        let mut invalid = wire;
        invalid.max_position_error_mm = f64::INFINITY;
        assert!(VerificationReport::try_from(invalid).is_err());
        assert!(
            rpc::ManufacturingReply::try_from(ManufacturingResponse::Error {
                error: ManufacturingError::new(
                    ManufacturingErrorCode::InvalidSpecification,
                    "invalid intent"
                ),
            })
            .is_err()
        );
        assert!(ManufacturingResponse::try_from(rpc::ManufacturingReply::default()).is_err());
    }
}

#[cfg(test)]
mod job_wire_tests {
    use super::*;
    #[test]
    fn complete_job_wire_round_trip_and_declaration_rejection() {
        let mut intent = decode_intent(include_bytes!(
            "../../../../fixtures/manufacturing/solid-fill.intent.json"
        ))
        .unwrap();
        let low = intent.printer.build_envelope.min;
        intent.printer.capabilities.output_dialect = OutputDialect::Marlin2SingleExtruderGcodeV1;
        intent.printer.workflow = JobWorkflow::CompleteMarlin {
            job: SingleExtruderJob {
                machine_id: "unqualified-wire-test".into(),
                firmware_version: "2.1.2.5".into(),
                homing_contract: HomingCoordinateContract::MarlinNativeCartesian,
                home_position_mm: low,
                nozzle_temperature_c: 200.0,
                bed_temperature_c: 60.0,
                minimum_extrusion_temperature_c: 170.0,
                maximum_nozzle_temperature_c: 250.0,
                maximum_bed_temperature_c: 100.0,
                prime_start_mm: [low[0] + 1.0, low[1] + 1.0, low[2] + 0.2],
                prime_end_mm: [low[0] + 11.0, low[1] + 1.0, low[2] + 0.2],
                prime_filament_length_mm: 1.0,
                prime_speed_mm_s: 5.0,
                park_xy_mm: [low[0], low[1]],
                park_clearance_mm: 10.0,
                lifecycle: FirmwareLifecycle::software_reference(),
                first_layer_nozzle_temperature_c: 200.0,
                first_layer_bed_temperature_c: 60.0,
                timing_model: None,
                delivery: None,
            },
        };
        let wire = rpc::ManufacturingIntent::try_from(intent.clone()).unwrap();
        assert_eq!(ManufacturingIntent::try_from(wire.clone()).unwrap(), intent);
        let mut missing = wire.clone();
        missing.printer.as_mut().unwrap().workflow = None;
        assert!(ManufacturingIntent::try_from(missing).is_err());
        let mut invalid = wire.clone();
        if let Some(rpc::job_workflow::Workflow::CompleteMarlin(job)) = &mut invalid
            .printer
            .as_mut()
            .unwrap()
            .workflow
            .as_mut()
            .unwrap()
            .workflow
        {
            job.homing_contract = 0;
        }
        assert!(ManufacturingIntent::try_from(invalid).is_err());
        let mut invalid = wire;
        if let Some(rpc::job_workflow::Workflow::CompleteMarlin(job)) = &mut invalid
            .printer
            .as_mut()
            .unwrap()
            .workflow
            .as_mut()
            .unwrap()
            .workflow
        {
            job.nozzle_temperature_c = f64::NAN;
        }
        assert!(ManufacturingIntent::try_from(invalid).is_err());
    }
}

impl TryFrom<rpc::SurfaceResolutionTotals> for SurfaceResolutionTotals {
    type Error = String;
    fn try_from(v: rpc::SurfaceResolutionTotals) -> Result<Self, String> {
        let totals = Self {
            evaluated_witnesses: v.evaluated_witnesses,
            resolved: v.resolved,
            ambiguous: v.ambiguous,
            below_nominal_resolution: v.below_nominal_resolution,
            unavailable: v.unavailable,
            coverage_complete: v.coverage_complete,
        };
        totals.validate().map_err(|e| e.to_string())?;
        Ok(totals)
    }
}
impl TryFrom<SurfaceResolutionTotals> for rpc::SurfaceResolutionTotals {
    type Error = String;
    fn try_from(v: SurfaceResolutionTotals) -> Result<Self, String> {
        v.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            evaluated_witnesses: v.evaluated_witnesses,
            resolved: v.resolved,
            ambiguous: v.ambiguous,
            below_nominal_resolution: v.below_nominal_resolution,
            unavailable: v.unavailable,
            coverage_complete: v.coverage_complete,
        })
    }
}

impl TryFrom<rpc::FixedDualConfiguration> for FixedDualConfiguration {
    type Error = String;
    fn try_from(value: rpc::FixedDualConfiguration) -> Result<Self, String> {
        match value {
            rpc::FixedDualConfiguration::Marlin2125NativeFixedHotends => {
                Ok(Self::Marlin2125NativeFixedHotends)
            }
            _ => Err("unsupported fixed-dual configuration".into()),
        }
    }
}
impl TryFrom<FixedDualConfiguration> for rpc::FixedDualConfiguration {
    type Error = String;
    fn try_from(value: FixedDualConfiguration) -> Result<Self, String> {
        Ok(match value {
            FixedDualConfiguration::Marlin2125NativeFixedHotends => {
                Self::Marlin2125NativeFixedHotends
            }
        })
    }
}

fn routing_label(value: &str) -> Result<(), String> {
    if value.trim().is_empty()
        || value.len() > MAX_MANUFACTURING_LABEL_BYTES
        || value.chars().any(char::is_control)
    {
        return Err("invalid routing label".into());
    }
    Ok(())
}

fn validate_loaded_material(value: &LoadedMaterial) -> Result<(), String> {
    for label in [&value.id, &value.revision, &value.polymer_family] {
        routing_label(label)?;
    }
    Ok(())
}
impl TryFrom<rpc::LoadedMaterial> for LoadedMaterial {
    type Error = String;
    fn try_from(value: rpc::LoadedMaterial) -> Result<Self, String> {
        let result = Self {
            id: value.id,
            revision: value.revision,
            polymer_family: value.polymer_family,
        };
        validate_loaded_material(&result)?;
        Ok(result)
    }
}
impl TryFrom<LoadedMaterial> for rpc::LoadedMaterial {
    type Error = String;
    fn try_from(value: LoadedMaterial) -> Result<Self, String> {
        validate_loaded_material(&value)?;
        Ok(Self {
            id: value.id,
            revision: value.revision,
            polymer_family: value.polymer_family,
        })
    }
}

fn validate_routed_tool(value: &FixedDualTool) -> Result<(), String> {
    routing_label(&value.id)?;
    routing_label(&value.feeder_id)?;
    validate_loaded_material(&value.material)?;
    if let Some(profile) = &value.material_profile {
        profile.validate().map_err(|e| e.to_string())?;
    }
    value
        .deposition_limits
        .validate()
        .map_err(|e| e.to_string())?;
    let temperature =
        |v: f64, maximum: f64| v.is_finite() && v >= 0.0 && v <= maximum && v.fract() == 0.0;
    if [
        value.nozzle_diameter_mm,
        value.filament_diameter_mm,
        value.waste_bead_width_mm,
        value.max_feed_mm_s,
        value.max_volumetric_flow_mm3_s,
        value.retract_filament_mm,
        value.retract_speed_mm_s,
        value.minimum_reprime_volume_mm3,
    ]
    .iter()
    .any(|v| !v.is_finite() || *v <= 0.0)
        || value
            .offset_xy_mm
            .iter()
            .chain(value.waste_line_xy_mm.iter().flatten())
            .any(|v| !v.is_finite())
        || value.waste_line_xy_mm[0] == value.waste_line_xy_mm[1]
        || !temperature(
            value.minimum_extrusion_temperature_c,
            value.maximum_nozzle_temperature_c,
        )
        || !temperature(
            value.nozzle_temperature_c,
            value.maximum_nozzle_temperature_c,
        )
        || !temperature(
            value.standby_temperature_c,
            value.maximum_nozzle_temperature_c,
        )
        || !temperature(value.maximum_nozzle_temperature_c, 500.0)
        || value.minimum_extrusion_temperature_c == 0.0
        || value.nozzle_temperature_c < value.minimum_extrusion_temperature_c
        || value.standby_temperature_c > value.nozzle_temperature_c
        || value.retract_filament_mm > 10.0
        || value.retract_speed_mm_s > value.max_feed_mm_s
    {
        return Err("invalid fixed-dual tool declaration".into());
    }
    Ok(())
}
impl TryFrom<rpc::FixedDualTool> for FixedDualTool {
    type Error = String;
    fn try_from(value: rpc::FixedDualTool) -> Result<Self, String> {
        let offset_xy_mm = value
            .offset_xy_mm
            .try_into()
            .map_err(|_| "tool offset requires exactly two coordinates")?;
        let [x0, y0, x1, y1]: [f64; 4] = value
            .waste_line_xy_mm
            .try_into()
            .map_err(|_| "waste line requires exactly four coordinates")?;
        let result = Self {
            id: value.id,
            feeder_id: value.feeder_id,
            material: required(value.material, "loaded material")?.try_into()?,
            material_profile: value.material_profile.map(TryInto::try_into).transpose()?,
            offset_xy_mm,
            nozzle_diameter_mm: value.nozzle_diameter_mm,
            filament_diameter_mm: value.filament_diameter_mm,
            waste_bead_width_mm: value.waste_bead_width_mm,
            deposition_limits: required(value.deposition_limits, "tool deposition limits")?
                .try_into()?,
            max_feed_mm_s: value.max_feed_mm_s,
            max_volumetric_flow_mm3_s: value.max_volumetric_flow_mm3_s,
            nozzle_temperature_c: value.nozzle_temperature_c,
            standby_temperature_c: value.standby_temperature_c,
            minimum_extrusion_temperature_c: value.minimum_extrusion_temperature_c,
            maximum_nozzle_temperature_c: value.maximum_nozzle_temperature_c,
            retract_filament_mm: value.retract_filament_mm,
            retract_speed_mm_s: value.retract_speed_mm_s,
            minimum_reprime_volume_mm3: value.minimum_reprime_volume_mm3,
            waste_line_xy_mm: [[x0, y0], [x1, y1]],
        };
        validate_routed_tool(&result)?;
        Ok(result)
    }
}
impl TryFrom<FixedDualTool> for rpc::FixedDualTool {
    type Error = String;
    fn try_from(value: FixedDualTool) -> Result<Self, String> {
        validate_routed_tool(&value)?;
        Ok(Self {
            id: value.id,
            feeder_id: value.feeder_id,
            material: Some(value.material.try_into()?),
            material_profile: value.material_profile.map(TryInto::try_into).transpose()?,
            offset_xy_mm: value.offset_xy_mm.to_vec(),
            nozzle_diameter_mm: value.nozzle_diameter_mm,
            filament_diameter_mm: value.filament_diameter_mm,
            waste_bead_width_mm: value.waste_bead_width_mm,
            deposition_limits: Some(value.deposition_limits.try_into()?),
            max_feed_mm_s: value.max_feed_mm_s,
            max_volumetric_flow_mm3_s: value.max_volumetric_flow_mm3_s,
            nozzle_temperature_c: value.nozzle_temperature_c,
            standby_temperature_c: value.standby_temperature_c,
            minimum_extrusion_temperature_c: value.minimum_extrusion_temperature_c,
            maximum_nozzle_temperature_c: value.maximum_nozzle_temperature_c,
            retract_filament_mm: value.retract_filament_mm,
            retract_speed_mm_s: value.retract_speed_mm_s,
            minimum_reprime_volume_mm3: value.minimum_reprime_volume_mm3,
            waste_line_xy_mm: value.waste_line_xy_mm.into_iter().flatten().collect(),
        })
    }
}

impl TryFrom<rpc::OccurrenceMaterialAssignment> for OccurrenceMaterialAssignment {
    type Error = String;
    fn try_from(value: rpc::OccurrenceMaterialAssignment) -> Result<Self, String> {
        let result = Self {
            occurrence_id: OccurrenceId::new(value.occurrence_id).map_err(|e| e.to_string())?,
            tool_id: value.tool_id,
            interior: value
                .interior
                .map(|binding| {
                    Ok::<_, String>(InteriorToolBinding {
                        policy_context: binding
                            .policy_context
                            .map(SourceHash::parse)
                            .transpose()
                            .map_err(|e| e.to_string())?,
                        tool_id: binding.tool_id,
                        bead_width_mm: binding.bead_width_mm,
                        policy_override: binding
                            .policy_override
                            .map(TryInto::try_into)
                            .transpose()?,
                    })
                })
                .transpose()?,
            material: match required(value.material, "occurrence material")? {
                rpc::occurrence_material_assignment::Material::Uniform(uniform) => {
                    routing_label(&uniform.material_id)?;
                    OccurrenceMaterial::Uniform {
                        material_id: uniform.material_id,
                    }
                }
                rpc::occurrence_material_assignment::Material::LayerCycle(cycle) => {
                    let material_ids: [String; 2] = cycle
                        .material_ids
                        .try_into()
                        .map_err(|_| "layer cycle requires exactly two material IDs")?;
                    for id in &material_ids {
                        routing_label(id)?;
                    }
                    OccurrenceMaterial::LayerCycle {
                        recipe: required(cycle.recipe, "occurrence layer cycle recipe")?
                            .try_into()?,
                        material_ids,
                    }
                }
            },
            work_envelope_mm: required(value.work_envelope_mm, "assignment work envelope")?
                .try_into()?,
        };
        validate_assignment_bounds(&result)?;
        Ok(result)
    }
}
impl TryFrom<OccurrenceMaterialAssignment> for rpc::OccurrenceMaterialAssignment {
    type Error = String;
    fn try_from(value: OccurrenceMaterialAssignment) -> Result<Self, String> {
        validate_assignment_bounds(&value)?;
        Ok(Self {
            occurrence_id: value.occurrence_id.get(),
            tool_id: value.tool_id,
            interior: value
                .interior
                .map(|binding| {
                    Ok::<_, String>(rpc::InteriorToolBinding {
                        policy_context: binding.policy_context.map(|hash| hash.as_str().to_owned()),
                        tool_id: binding.tool_id,
                        bead_width_mm: binding.bead_width_mm,
                        policy_override: binding
                            .policy_override
                            .map(TryInto::try_into)
                            .transpose()?,
                    })
                })
                .transpose()?,
            material: Some(match value.material {
                OccurrenceMaterial::Uniform { material_id } => {
                    rpc::occurrence_material_assignment::Material::Uniform(
                        rpc::UniformOccurrenceMaterial { material_id },
                    )
                }
                OccurrenceMaterial::LayerCycle {
                    recipe,
                    material_ids,
                } => rpc::occurrence_material_assignment::Material::LayerCycle(
                    rpc::LayerCycleOccurrenceMaterial {
                        recipe: Some((&recipe).try_into()?),
                        material_ids: material_ids.into(),
                    },
                ),
            }),
            work_envelope_mm: Some(value.work_envelope_mm.try_into()?),
        })
    }
}

impl TryFrom<rpc::PlanarTKeyJoin> for PlanarTKeyJoin {
    type Error = String;
    fn try_from(v: rpc::PlanarTKeyJoin) -> Result<Self, String> {
        let result = Self {
            reach_into_region_mm: v.reach_into_region_mm,
            reach_into_base_mm: v.reach_into_base_mm,
            pitch_mm: v.pitch_mm,
            stem_width_mm: v.stem_width_mm,
            head_width_mm: v.head_width_mm,
            head_depth_mm: v.head_depth_mm,
            edge_margin_mm: v.edge_margin_mm,
            end_collar_height_mm: v.end_collar_height_mm,
            collar_head_width_mm: v.collar_head_width_mm,
        };
        result.validate().map_err(|e| e.to_string())?;
        Ok(result)
    }
}
impl TryFrom<PlanarTKeyJoin> for rpc::PlanarTKeyJoin {
    type Error = String;
    fn try_from(v: PlanarTKeyJoin) -> Result<Self, String> {
        v.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            reach_into_region_mm: v.reach_into_region_mm,
            reach_into_base_mm: v.reach_into_base_mm,
            pitch_mm: v.pitch_mm,
            stem_width_mm: v.stem_width_mm,
            head_width_mm: v.head_width_mm,
            head_depth_mm: v.head_depth_mm,
            edge_margin_mm: v.edge_margin_mm,
            end_collar_height_mm: v.end_collar_height_mm,
            collar_head_width_mm: v.collar_head_width_mm,
        })
    }
}
impl TryFrom<rpc::FunctionalInterfacePolicy> for FunctionalInterfacePolicy {
    type Error = String;
    fn try_from(value: rpc::FunctionalInterfacePolicy) -> Result<Self, String> {
        match value {
            rpc::FunctionalInterfacePolicy::DeclaredSameFamily => Ok(Self::DeclaredSameFamily),
            rpc::FunctionalInterfacePolicy::MechanicalCapture => Ok(Self::MechanicalCapture),
            rpc::FunctionalInterfacePolicy::Unspecified => {
                Err("unspecified functional interface policy".into())
            }
        }
    }
}
impl TryFrom<FunctionalInterfacePolicy> for rpc::FunctionalInterfacePolicy {
    type Error = String;
    fn try_from(value: FunctionalInterfacePolicy) -> Result<Self, String> {
        Ok(match value {
            FunctionalInterfacePolicy::DeclaredSameFamily => Self::DeclaredSameFamily,
            FunctionalInterfacePolicy::MechanicalCapture => Self::MechanicalCapture,
        })
    }
}
impl TryFrom<rpc::FunctionalFacePatch> for FunctionalFacePatch {
    type Error = String;
    fn try_from(v: rpc::FunctionalFacePatch) -> Result<Self, String> {
        let result = Self {
            horizontal_mm: v
                .horizontal_mm
                .try_into()
                .map_err(|_| "functional patch horizontal interval requires two endpoints")?,
            source_z_mm: v
                .source_z_mm
                .try_into()
                .map_err(|_| "functional patch source interval requires two endpoints")?,
        };
        result.validate().map_err(|e| e.to_string())?;
        Ok(result)
    }
}
impl TryFrom<FunctionalFacePatch> for rpc::FunctionalFacePatch {
    type Error = String;
    fn try_from(v: FunctionalFacePatch) -> Result<Self, String> {
        v.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            horizontal_mm: v.horizontal_mm.into(),
            source_z_mm: v.source_z_mm.into(),
        })
    }
}

impl TryFrom<rpc::FunctionalMaterialConstruction> for FunctionalMaterialConstruction {
    type Error = String;
    fn try_from(v: rpc::FunctionalMaterialConstruction) -> Result<Self, String> {
        let result = Self {
            interface_policy: rpc::FunctionalInterfacePolicy::try_from(v.interface_policy)
                .map_err(|_| "unknown functional interface policy")?
                .try_into()?,
            occurrence_id: OccurrenceId::new(v.occurrence_id).map_err(|e| e.to_string())?,
            definition_id: DefinitionId::parse(v.definition_id).map_err(|e| e.to_string())?,
            source_hash: SourceHash::parse(v.source_hash).map_err(|e| e.to_string())?,
            face_id: crate::geometry::FaceId::parse(v.face_id).map_err(|e| e.to_string())?,
            face_patch: match required(v.face_patch, "functional face patch or explicit null")? {
                rpc::functional_material_construction::FacePatch::Patch(patch) => {
                    Some(patch.try_into()?)
                }
                rpc::functional_material_construction::FacePatch::NoFacePatch(true) => None,
                _ => return Err("functional face patch null sentinel must be true".into()),
            },
            material_id: v.material_id,
            base_material_id: v.base_material_id,
            minimum_pure_depth_mm: v.minimum_pure_depth_mm,
            minimum_solid_base_root_depth_mm: v.minimum_solid_base_root_depth_mm,
            join: required(v.join, "functional T-key join")?.try_into()?,
        };
        result.validate_dimensions().map_err(|e| e.to_string())?;
        Ok(result)
    }
}
impl TryFrom<FunctionalMaterialConstruction> for rpc::FunctionalMaterialConstruction {
    type Error = String;
    fn try_from(v: FunctionalMaterialConstruction) -> Result<Self, String> {
        v.validate_dimensions().map_err(|e| e.to_string())?;
        Ok(Self {
            interface_policy: rpc::FunctionalInterfacePolicy::try_from(v.interface_policy)? as i32,
            occurrence_id: v.occurrence_id.get(),
            definition_id: v.definition_id.into(),
            source_hash: v.source_hash.into(),
            face_id: v.face_id.into(),
            face_patch: Some(match v.face_patch {
                Some(patch) => {
                    rpc::functional_material_construction::FacePatch::Patch(patch.try_into()?)
                }
                None => rpc::functional_material_construction::FacePatch::NoFacePatch(true),
            }),
            material_id: v.material_id,
            base_material_id: v.base_material_id,
            minimum_pure_depth_mm: v.minimum_pure_depth_mm,
            minimum_solid_base_root_depth_mm: v.minimum_solid_base_root_depth_mm,
            join: Some(v.join.try_into()?),
        })
    }
}

impl TryFrom<rpc::FunctionalBaseSolidZone> for FunctionalBaseSolidZone {
    type Error = String;
    fn try_from(value: rpc::FunctionalBaseSolidZone) -> Result<Self, String> {
        let kind = match rpc::FunctionalBaseSolidZoneKind::try_from(value.kind)
            .map_err(|_| "unknown functional solid base zone kind")?
        {
            rpc::FunctionalBaseSolidZoneKind::Root => FunctionalBaseSolidZoneKind::Root,
            rpc::FunctionalBaseSolidZoneKind::LowerLanding => {
                FunctionalBaseSolidZoneKind::LowerLanding
            }
            rpc::FunctionalBaseSolidZoneKind::UpperCover => FunctionalBaseSolidZoneKind::UpperCover,
            _ => return Err("functional solid base zone kind is required".into()),
        };
        let result = Self {
            kind,
            inward_depth_mm: value
                .inward_depth_mm
                .try_into()
                .map_err(|_| "functional solid base zone depth requires two endpoints")?,
            physical_z_mm: value
                .physical_z_mm
                .try_into()
                .map_err(|_| "functional solid base zone Z requires two endpoints")?,
        };
        result
            .validate_values()
            .map_err(|error| error.to_string())?;
        Ok(result)
    }
}

impl TryFrom<FunctionalBaseSolidZone> for rpc::FunctionalBaseSolidZone {
    type Error = String;
    fn try_from(value: FunctionalBaseSolidZone) -> Result<Self, String> {
        value.validate_values().map_err(|error| error.to_string())?;
        Ok(Self {
            kind: match value.kind {
                FunctionalBaseSolidZoneKind::Root => rpc::FunctionalBaseSolidZoneKind::Root,
                FunctionalBaseSolidZoneKind::LowerLanding => {
                    rpc::FunctionalBaseSolidZoneKind::LowerLanding
                }
                FunctionalBaseSolidZoneKind::UpperCover => {
                    rpc::FunctionalBaseSolidZoneKind::UpperCover
                }
            } as i32,
            inward_depth_mm: value.inward_depth_mm.into(),
            physical_z_mm: value.physical_z_mm.into(),
        })
    }
}

impl TryFrom<rpc::FunctionalMaterialFrame> for FunctionalMaterialFrame {
    type Error = String;
    fn try_from(v: rpc::FunctionalMaterialFrame) -> Result<Self, String> {
        if v.solid_base_zones.len() > MAX_FUNCTIONAL_BASE_SOLID_ZONES {
            return Err("functional solid base zone limit exceeded".into());
        }
        if v.key_centers_u_mm.len() > MAX_FUNCTIONAL_KEYS {
            return Err("functional key count exceeds sixteen".into());
        }
        let result = Self {
            occurrence_id: OccurrenceId::new(v.occurrence_id).map_err(|e| e.to_string())?,
            definition_id: DefinitionId::parse(v.definition_id).map_err(|e| e.to_string())?,
            source_hash: SourceHash::parse(v.source_hash).map_err(|e| e.to_string())?,
            face_id: crate::geometry::FaceId::parse(v.face_id).map_err(|e| e.to_string())?,
            origin_mm: required(v.origin_mm, "functional source origin")?.try_into()?,
            world_origin_mm: required(v.world_origin_mm, "functional world origin")?.try_into()?,
            stock_bounds_mm: required(v.stock_bounds_mm, "functional stock bounds")?.try_into()?,
            horizontal_direction: required(
                v.horizontal_direction,
                "functional horizontal direction",
            )?
            .try_into()?,
            outward_normal: required(v.outward_normal, "functional outward normal")?.try_into()?,
            width_mm: v.width_mm,
            source_z_mm: v
                .source_z_mm
                .try_into()
                .map_err(|_| "functional source interval requires two endpoints")?,
            selected_u_mm: v
                .selected_u_mm
                .try_into()
                .map_err(|_| "functional selected U interval requires two endpoints")?,
            region_z_mm: v
                .region_z_mm
                .try_into()
                .map_err(|_| "functional active world interval requires two endpoints")?,
            key_middle_z_mm: v
                .key_middle_z_mm
                .try_into()
                .map_err(|_| "functional middle interval requires two endpoints")?,
            key_centers_u_mm: v.key_centers_u_mm,
            solid_base_zones: v
                .solid_base_zones
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
        };
        result.validate_values().map_err(|e| e.to_string())?;
        Ok(result)
    }
}
impl TryFrom<FunctionalMaterialFrame> for rpc::FunctionalMaterialFrame {
    type Error = String;
    fn try_from(v: FunctionalMaterialFrame) -> Result<Self, String> {
        v.validate_values().map_err(|e| e.to_string())?;
        Ok(Self {
            occurrence_id: v.occurrence_id.get(),
            definition_id: v.definition_id.into(),
            source_hash: v.source_hash.into(),
            face_id: v.face_id.into(),
            origin_mm: Some(v.origin_mm.try_into()?),
            world_origin_mm: Some(v.world_origin_mm.try_into()?),
            stock_bounds_mm: Some(v.stock_bounds_mm.try_into()?),
            horizontal_direction: Some(v.horizontal_direction.try_into()?),
            outward_normal: Some(v.outward_normal.try_into()?),
            width_mm: v.width_mm,
            source_z_mm: v.source_z_mm.into(),
            selected_u_mm: v.selected_u_mm.into(),
            region_z_mm: v.region_z_mm.into(),
            key_middle_z_mm: v.key_middle_z_mm.into(),
            key_centers_u_mm: v.key_centers_u_mm,
            solid_base_zones: v
                .solid_base_zones
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
        })
    }
}

impl TryFrom<rpc::FixedDualJob> for FixedDualJob {
    type Error = String;
    fn try_from(value: rpc::FixedDualJob) -> Result<Self, String> {
        let tools: [rpc::FixedDualTool; 2] = value
            .tools
            .try_into()
            .map_err(|_| "fixed-dual job requires exactly two tools")?;
        if value.assignments.is_empty()
            || value.assignments.len() > crate::geometry::MAX_OCCURRENCES as usize
            || value.surface_constructions.len() > 16
        {
            return Err("fixed-dual assignment/construction limits exceeded".into());
        }
        if rpc::HomingCoordinateContract::try_from(value.homing_contract)
            .map_err(|e| e.to_string())?
            != rpc::HomingCoordinateContract::MarlinNativeCartesian
        {
            return Err("unsupported fixed-dual homing contract".into());
        }
        let [tool0, tool1] = tools;
        let result = Self {
            interior_goal: value.interior_goal.map(TryInto::try_into).transpose()?,
            timing_model: value.timing_model.map(TryInto::try_into).transpose()?,
            machine_id: value.machine_id,
            configuration: rpc::FixedDualConfiguration::try_from(value.configuration)
                .map_err(|e| e.to_string())?
                .try_into()?,
            firmware_revision: value.firmware_revision,
            homing_contract: HomingCoordinateContract::MarlinNativeCartesian,
            home_position_mm: required(value.home_position_mm, "fixed-dual home")?.try_into()?,
            bed_temperature_c: value.bed_temperature_c,
            maximum_bed_temperature_c: value.maximum_bed_temperature_c,
            tools: [tool0.try_into()?, tool1.try_into()?],
            assignments: value
                .assignments
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
            surface_constructions: value
                .surface_constructions
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
            functional_construction: match required(
                value.functional_construction,
                "functional construction or explicit null",
            )? {
                rpc::fixed_dual_job::FunctionalConstruction::FunctionalMaterial(v) => {
                    Some((*v).try_into()?)
                }
                rpc::fixed_dual_job::FunctionalConstruction::NoFunctionalConstruction(true) => None,
                _ => return Err("functional construction null sentinel must be true".into()),
            },
            transition_lift_mm: value.transition_lift_mm,
            carriage_travel_bounds_mm: required(
                value.carriage_travel_bounds_mm,
                "carriage travel bounds",
            )?
            .try_into()?,
            carriage_body_bounds_mm: required(
                value.carriage_body_bounds_mm,
                "carriage body bounds",
            )?
            .try_into()?,
            inactive_nozzle_radius_mm: value.inactive_nozzle_radius_mm,
            park_position_mm: required(value.park_position_mm, "fixed-dual park")?.try_into()?,
        };
        result.validate_declaration().map_err(|e| e.to_string())?;
        Ok(result)
    }
}
impl TryFrom<FixedDualJob> for rpc::FixedDualJob {
    type Error = String;
    fn try_from(value: FixedDualJob) -> Result<Self, String> {
        value.validate_declaration().map_err(|e| e.to_string())?;
        Ok(Self {
            interior_goal: value.interior_goal.map(TryInto::try_into).transpose()?,
            timing_model: value.timing_model.map(TryInto::try_into).transpose()?,
            machine_id: value.machine_id,
            configuration: rpc::FixedDualConfiguration::try_from(value.configuration)? as i32,
            firmware_revision: value.firmware_revision,
            homing_contract: match value.homing_contract {
                HomingCoordinateContract::MarlinNativeCartesian => {
                    rpc::HomingCoordinateContract::MarlinNativeCartesian as i32
                }
            },
            home_position_mm: Some(value.home_position_mm.try_into()?),
            bed_temperature_c: value.bed_temperature_c,
            maximum_bed_temperature_c: value.maximum_bed_temperature_c,
            tools: value
                .tools
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
            surface_constructions: value
                .surface_constructions
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
            functional_construction: Some(match value.functional_construction {
                Some(v) => rpc::fixed_dual_job::FunctionalConstruction::FunctionalMaterial(
                    Box::new(v.try_into()?),
                ),
                None => rpc::fixed_dual_job::FunctionalConstruction::NoFunctionalConstruction(true),
            }),
            assignments: value
                .assignments
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
            transition_lift_mm: value.transition_lift_mm,
            carriage_travel_bounds_mm: Some(value.carriage_travel_bounds_mm.try_into()?),
            carriage_body_bounds_mm: Some(value.carriage_body_bounds_mm.try_into()?),
            inactive_nozzle_radius_mm: value.inactive_nozzle_radius_mm,
            park_position_mm: Some(value.park_position_mm.try_into()?),
        })
    }
}

fn validate_tool_accounting(value: &RoutedToolAccounting) -> Result<(), String> {
    routing_label(&value.material_id)?;
    if value.tool > 1
        || value.waste_deposition_segments == 0
        || [value.waste_filament_length_mm, value.waste_volume_mm3]
            .iter()
            .any(|v| !v.is_finite() || *v <= 0.0)
        || !value.model_filament_length_mm.is_finite()
        || !value.model_volume_mm3.is_finite()
        || (if value.model_deposition_segments == 0 {
            value.model_filament_length_mm != 0.0 || value.model_volume_mm3 != 0.0
        } else {
            value.model_filament_length_mm <= 0.0 || value.model_volume_mm3 <= 0.0
        })
        || !value.outstanding_retraction_mm.is_finite()
        || value.outstanding_retraction_mm < 0.0
        || value
            .model_deposition_segments
            .checked_add(value.waste_deposition_segments)
            .is_none()
    {
        return Err("invalid routed tool accounting".into());
    }
    Ok(())
}
impl TryFrom<rpc::RoutedToolAccounting> for RoutedToolAccounting {
    type Error = String;
    fn try_from(value: rpc::RoutedToolAccounting) -> Result<Self, String> {
        let result = Self {
            tool: value
                .tool
                .try_into()
                .map_err(|_| "routed tool index exceeds u8")?,
            material_id: value.material_id,
            model_deposition_segments: value.model_deposition_segments,
            model_filament_length_mm: value.model_filament_length_mm,
            model_volume_mm3: value.model_volume_mm3,
            waste_deposition_segments: value.waste_deposition_segments,
            waste_filament_length_mm: value.waste_filament_length_mm,
            waste_volume_mm3: value.waste_volume_mm3,
            outstanding_retraction_mm: value.outstanding_retraction_mm,
        };
        validate_tool_accounting(&result)?;
        Ok(result)
    }
}
impl TryFrom<RoutedToolAccounting> for rpc::RoutedToolAccounting {
    type Error = String;
    fn try_from(value: RoutedToolAccounting) -> Result<Self, String> {
        validate_tool_accounting(&value)?;
        Ok(Self {
            tool: value.tool.into(),
            material_id: value.material_id,
            model_deposition_segments: value.model_deposition_segments,
            model_filament_length_mm: value.model_filament_length_mm,
            model_volume_mm3: value.model_volume_mm3,
            waste_deposition_segments: value.waste_deposition_segments,
            waste_filament_length_mm: value.waste_filament_length_mm,
            waste_volume_mm3: value.waste_volume_mm3,
            outstanding_retraction_mm: value.outstanding_retraction_mm,
        })
    }
}
impl TryFrom<rpc::FixedDualVerification> for FixedDualVerification {
    type Error = String;
    fn try_from(value: rpc::FixedDualVerification) -> Result<Self, String> {
        let [tool0, tool1]: [rpc::RoutedToolAccounting; 2] = value
            .tools
            .try_into()
            .map_err(|_| "routing accounting requires exactly two tools")?;
        let result = Self {
            selection_count: value.selection_count,
            tools: [tool0.try_into()?, tool1.try_into()?],
        };
        result.validate().map_err(|e| e.to_string())?;
        Ok(result)
    }
}
impl TryFrom<FixedDualVerification> for rpc::FixedDualVerification {
    type Error = String;
    fn try_from(value: FixedDualVerification) -> Result<Self, String> {
        value.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            selection_count: value.selection_count,
            tools: value
                .tools
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
        })
    }
}

fn validate_assignment_bounds(value: &OccurrenceMaterialAssignment) -> Result<(), String> {
    if let Some(binding) = &value.interior {
        routing_label(&binding.tool_id)?;
        if !binding.bead_width_mm.is_finite() || binding.bead_width_mm <= 0.0 {
            return Err("invalid interior bead width".into());
        }
    }
    if let Some(id) = &value.tool_id {
        routing_label(id)?;
    }
    value
        .work_envelope_mm
        .validate()
        .map_err(|e| e.to_string())?;
    if (0..3).any(|axis| {
        value.work_envelope_mm.min[axis] >= value.work_envelope_mm.max[axis]
            || !(value.work_envelope_mm.max[axis] - value.work_envelope_mm.min[axis]).is_finite()
    }) {
        return Err("routing requires finite positive box dimensions".into());
    }
    value
        .material
        .validate_for_z_bounds([value.work_envelope_mm.min[2], value.work_envelope_mm.max[2]])
        .map_err(|error| error.to_string())?;
    Ok(())
}

#[cfg(test)]
mod fixed_dual_wire_tests {
    use super::*;

    #[test]
    fn explicit_same_material_tool_bindings_round_trip() {
        let mut domain = job();
        domain.tools[1].material = domain.tools[0].material.clone();
        for (index, assignment) in domain.assignments.iter_mut().enumerate() {
            assignment.material = OccurrenceMaterial::Uniform {
                material_id: domain.tools[0].material.id.clone(),
            };
            assignment.tool_id = Some(domain.tools[index].id.clone());
        }
        domain.validate_declaration().unwrap();
        let wire: rpc::FixedDualJob = domain.clone().try_into().unwrap();
        assert_eq!(FixedDualJob::try_from(wire).unwrap(), domain);
    }

    #[test]
    fn functional_native_round_trip_and_strict_presence_dimensions_and_source() {
        use prost::Message;
        let mut domain = job();
        domain.assignments.truncate(1);
        domain.functional_construction = Some(FunctionalMaterialConstruction {
            interface_policy: FunctionalInterfacePolicy::DeclaredSameFamily,
            occurrence_id: domain.assignments[0].occurrence_id,
            definition_id: DefinitionId::from_source_sha256(&[7; 32]),
            source_hash: SourceHash::from_bytes(b"functional-source"),
            face_id: crate::geometry::FaceId::parse("step:1").unwrap(),
            material_id: domain.tools[1].material.id.clone(),
            base_material_id: domain.tools[0].material.id.clone(),
            minimum_pure_depth_mm: 2.0,
            minimum_solid_base_root_depth_mm: 0.8,
            face_patch: None,
            join: PlanarTKeyJoin {
                reach_into_region_mm: 2.0,
                reach_into_base_mm: 3.0,
                pitch_mm: 10.0,
                stem_width_mm: 2.0,
                head_width_mm: 6.0,
                head_depth_mm: 1.0,
                edge_margin_mm: 1.0,
                end_collar_height_mm: 1.0,
                collar_head_width_mm: 4.0,
            },
        });
        let wire = rpc::FixedDualJob::try_from(domain.clone()).unwrap();
        let decoded = rpc::FixedDualJob::decode(wire.encode_to_vec().as_slice()).unwrap();
        assert_eq!(FixedDualJob::try_from(decoded).unwrap(), domain);
        let mut omitted = wire.clone();
        omitted.functional_construction = None;
        assert!(FixedDualJob::try_from(omitted).is_err());
        let mut invalid_null = wire.clone();
        invalid_null.functional_construction =
            Some(rpc::fixed_dual_job::FunctionalConstruction::NoFunctionalConstruction(false));
        assert!(FixedDualJob::try_from(invalid_null).is_err());
        let mut mixed = domain.clone();
        mixed.tools[1].material.polymer_family = "TPU".into();
        assert!(rpc::FixedDualJob::try_from(mixed.clone()).is_err());
        mixed
            .functional_construction
            .as_mut()
            .unwrap()
            .interface_policy = FunctionalInterfacePolicy::MechanicalCapture;
        let wire_mixed = rpc::FixedDualJob::try_from(mixed.clone()).unwrap();
        let decoded = rpc::FixedDualJob::decode(wire_mixed.encode_to_vec().as_slice()).unwrap();
        assert_eq!(FixedDualJob::try_from(decoded).unwrap(), mixed);
        let original = domain.functional_construction.as_ref().unwrap();
        let wire_construction =
            rpc::FunctionalMaterialConstruction::try_from(original.clone()).unwrap();
        for depth in [0.0, -0.8, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut bad = wire_construction.clone();
            bad.minimum_solid_base_root_depth_mm = depth;
            let decoded =
                rpc::FunctionalMaterialConstruction::decode(bad.encode_to_vec().as_slice())
                    .unwrap();
            assert!(FunctionalMaterialConstruction::try_from(decoded).is_err());
            let mut bad = original.clone();
            bad.minimum_solid_base_root_depth_mm = depth;
            assert!(rpc::FunctionalMaterialConstruction::try_from(bad).is_err());
        }
        for policy in [
            FunctionalInterfacePolicy::DeclaredSameFamily,
            FunctionalInterfacePolicy::MechanicalCapture,
        ] {
            let mut construction = original.clone();
            construction.interface_policy = policy;
            let wire = rpc::FunctionalMaterialConstruction::try_from(construction.clone()).unwrap();
            let decoded =
                rpc::FunctionalMaterialConstruction::decode(wire.encode_to_vec().as_slice())
                    .unwrap();
            assert_eq!(
                FunctionalMaterialConstruction::try_from(decoded).unwrap(),
                construction
            );
        }
        let patch = FunctionalFacePatch {
            horizontal_mm: [2.0, 14.0],
            source_z_mm: [-1.0, 9.0],
        };
        let mut partial = original.clone();
        partial.face_patch = Some(patch.clone());
        let wire_partial = rpc::FunctionalMaterialConstruction::try_from(partial.clone()).unwrap();
        let decoded =
            rpc::FunctionalMaterialConstruction::decode(wire_partial.encode_to_vec().as_slice())
                .unwrap();
        assert_eq!(
            FunctionalMaterialConstruction::try_from(decoded).unwrap(),
            partial
        );
        for face_patch in [
            None,
            Some(rpc::functional_material_construction::FacePatch::NoFacePatch(false)),
        ] {
            let mut bad = wire_construction.clone();
            bad.face_patch = face_patch;
            let decoded =
                rpc::FunctionalMaterialConstruction::decode(bad.encode_to_vec().as_slice())
                    .unwrap();
            assert!(FunctionalMaterialConstruction::try_from(decoded).is_err());
        }
        // An unknown selection tag cannot substitute for explicit patch/null presence.
        let mut unknown = wire_construction.clone();
        unknown.face_patch = None;
        let mut bytes = unknown.encode_to_vec();
        bytes.extend_from_slice(&[0x72, 0]); // field14, length-delimited empty value
        let decoded = rpc::FunctionalMaterialConstruction::decode(bytes.as_slice()).unwrap();
        assert!(FunctionalMaterialConstruction::try_from(decoded).is_err());
        for change in 0..10 {
            let mut bad_patch = rpc::FunctionalFacePatch::try_from(patch.clone()).unwrap();
            match change {
                0 => bad_patch.horizontal_mm.clear(),
                1 => bad_patch.source_z_mm.clear(),
                2 => bad_patch.horizontal_mm.push(20.0),
                3 => bad_patch.source_z_mm = vec![0.0],
                4 => bad_patch.horizontal_mm = vec![-1.0, 14.0],
                5 => bad_patch.horizontal_mm = vec![2.0, 2.0],
                6 => bad_patch.source_z_mm = vec![9.0, -1.0],
                7 => bad_patch.horizontal_mm[1] = f64::INFINITY,
                8 => bad_patch.source_z_mm[0] = f64::NAN,
                _ => bad_patch.source_z_mm = vec![-f64::MAX, f64::MAX],
            }
            let mut bad = wire_construction.clone();
            bad.face_patch = Some(rpc::functional_material_construction::FacePatch::Patch(
                bad_patch,
            ));
            assert!(
                FunctionalMaterialConstruction::try_from(bad).is_err(),
                "patch change {change}"
            );
        }
        for (horizontal_mm, source_z_mm) in [
            ([2.0, f64::NAN], [-1.0, 9.0]),
            ([2.0, 14.0], [-1.0, f64::INFINITY]),
            ([14.0, 2.0], [-1.0, 9.0]),
        ] {
            let mut bad = original.clone();
            bad.face_patch = Some(FunctionalFacePatch {
                horizontal_mm,
                source_z_mm,
            });
            assert!(rpc::FunctionalMaterialConstruction::try_from(bad).is_err());
        }
        // Encoding zero omits the field in proto3, so this also exercises absence.
        for policy in [0, -1, i32::MAX] {
            let mut bad = wire_construction.clone();
            bad.interface_policy = policy;
            let decoded =
                rpc::FunctionalMaterialConstruction::decode(bad.encode_to_vec().as_slice())
                    .unwrap();
            assert!(FunctionalMaterialConstruction::try_from(decoded).is_err());
        }
        for change in 0..8 {
            let mut bad = wire_construction.clone();
            match change {
                0 => bad.join = None,
                1 => bad.join.as_mut().unwrap().head_width_mm = f64::NAN,
                2 => bad.join.as_mut().unwrap().collar_head_width_mm = f64::INFINITY,
                3 => bad.join.as_mut().unwrap().collar_head_width_mm = original.join.stem_width_mm,
                4 => bad.occurrence_id = 0,
                5 => bad.face_id = "not-a-face".into(),
                6 => bad.source_hash = "not-a-hash".into(),
                _ => bad.definition_id = "not-a-definition".into(),
            }
            assert!(
                FunctionalMaterialConstruction::try_from(bad).is_err(),
                "change {change}"
            );
        }
        let mut bad = domain.clone();
        bad.functional_construction
            .as_mut()
            .unwrap()
            .join
            .head_width_mm = f64::NAN;
        assert!(rpc::FixedDualJob::try_from(bad).is_err());
        let mut bad = domain;
        bad.functional_construction.as_mut().unwrap().occurrence_id = OccurrenceId::new(2).unwrap();
        assert!(rpc::FixedDualJob::try_from(bad).is_err());
    }
    use crate::geometry::AabbMm;

    fn job() -> FixedDualJob {
        let intent = decode_intent(include_bytes!(
            "../../../../fixtures/manufacturing/solid-fill.intent.json"
        ))
        .unwrap();
        let tool = |index: usize| FixedDualTool {
            waste_bead_width_mm: 0.45,
            material_profile: None,
            id: format!("tool-{index}"),
            feeder_id: format!("feeder-{index}"),
            material: LoadedMaterial {
                id: format!("material-{index}"),
                revision: "declared-1".into(),
                polymer_family: "PLA".into(),
            },
            offset_xy_mm: [index as f64 * 20.0, 0.0],
            nozzle_diameter_mm: 0.4,
            filament_diameter_mm: 1.75,
            deposition_limits: intent.printer.deposition_limits,
            max_feed_mm_s: 100.0,
            max_volumetric_flow_mm3_s: 10.0,
            nozzle_temperature_c: 200.0,
            standby_temperature_c: 150.0,
            minimum_extrusion_temperature_c: 170.0,
            maximum_nozzle_temperature_c: 250.0,
            retract_filament_mm: 1.0,
            retract_speed_mm_s: 10.0,
            minimum_reprime_volume_mm3: 1.0,
            waste_line_xy_mm: [
                [index as f64 * 30.0, 1.0],
                [index as f64 * 30.0 + 10.0, 1.0],
            ],
        };
        FixedDualJob {
            interior_goal: None,
            timing_model: None,
            machine_id: "software-wire-test".into(),
            configuration: FixedDualConfiguration::Marlin2125NativeFixedHotends,
            firmware_revision: FIXED_DUAL_FIRMWARE_REVISION.into(),
            homing_contract: HomingCoordinateContract::MarlinNativeCartesian,
            home_position_mm: [0.0; 3],
            bed_temperature_c: 60.0,
            maximum_bed_temperature_c: 100.0,
            tools: [tool(0), tool(1)],
            surface_constructions: Vec::new(),
            functional_construction: None,
            assignments: (0..2)
                .map(|index| OccurrenceMaterialAssignment {
                    interior: None,
                    tool_id: None,
                    occurrence_id: OccurrenceId::new(index as u32 + 1).unwrap(),
                    material: OccurrenceMaterial::Uniform {
                        material_id: format!("material-{index}"),
                    },
                    work_envelope_mm: AabbMm::new(
                        [index as f64 * 40.0, 10.0, 0.0],
                        [index as f64 * 40.0 + 20.0, 30.0, 20.0],
                    )
                    .unwrap(),
                })
                .collect(),
            transition_lift_mm: 2.0,
            carriage_travel_bounds_mm: AabbMm::new([-30.0, -30.0, 0.0], [200.0; 3]).unwrap(),
            carriage_body_bounds_mm: AabbMm::new([-5.0, -5.0, 1.0], [25.0, 5.0, 10.0]).unwrap(),
            inactive_nozzle_radius_mm: 0.5,
            park_position_mm: [0.0, 0.0, 30.0],
        }
    }

    #[test]
    fn fixed_dual_workflow_round_trip_and_strict_declarations() {
        let job = job();
        let workflow = JobWorkflow::FixedDualMarlin { job: job.clone() };
        let wire = rpc::JobWorkflow::try_from(workflow.clone()).unwrap();
        assert_eq!(JobWorkflow::try_from(wire).unwrap(), workflow);
        let wire = rpc::FixedDualJob::try_from(job.clone()).unwrap();
        assert_eq!(FixedDualJob::try_from(wire.clone()).unwrap(), job);
        for count in [0, 1, 3] {
            let mut invalid = wire.clone();
            invalid.tools = vec![wire.tools[0].clone(); count];
            assert!(FixedDualJob::try_from(invalid).is_err());
            let mut invalid = wire.clone();
            invalid.assignments = vec![wire.assignments[0].clone(); count];
            assert_eq!(FixedDualJob::try_from(invalid).is_err(), count != 1);
        }
        for enum_value in [0, 999] {
            let mut invalid = wire.clone();
            invalid.configuration = enum_value;
            assert!(FixedDualJob::try_from(invalid).is_err());
            let mut invalid = wire.clone();
            invalid.homing_contract = enum_value;
            assert!(FixedDualJob::try_from(invalid).is_err());
        }
        let mut invalid = wire.clone();
        invalid.tools[0].material = None;
        assert!(FixedDualJob::try_from(invalid).is_err());
        let mut invalid = wire.clone();
        invalid.tools[0].deposition_limits = None;
        assert!(FixedDualJob::try_from(invalid).is_err());
        for coordinates in [vec![], vec![0.0], vec![0.0; 3]] {
            let mut invalid = wire.clone();
            invalid.tools[0].offset_xy_mm = coordinates;
            assert!(FixedDualJob::try_from(invalid).is_err());
        }
        for count in [0, 3, 5] {
            let mut invalid = wire.clone();
            invalid.tools[0].waste_line_xy_mm = vec![0.0; count];
            assert!(FixedDualJob::try_from(invalid).is_err());
        }
        let mut invalid = wire.clone();
        invalid.home_position_mm = None;
        assert!(FixedDualJob::try_from(invalid).is_err());
        let mut invalid = wire.clone();
        invalid.assignments[0].work_envelope_mm = None;
        assert!(FixedDualJob::try_from(invalid).is_err());
        let mut invalid = wire.clone();
        invalid.assignments[0].material = None;
        assert!(FixedDualJob::try_from(invalid).is_err());
        let cycle = rpc::LayerCycleOccurrenceMaterial {
            recipe: Some(rpc::OpticalLayerCycle {
                slots: vec![
                    rpc::OpticalSlot {
                        material: 0,
                        height_mm: 0.2,
                    },
                    rpc::OpticalSlot {
                        material: 1,
                        height_mm: 0.2,
                    },
                ],
                phase_slot: 0,
                origin_z_mm: 0.0,
            }),
            material_ids: vec!["material-0".into(), "material-1".into()],
        };
        for mutation in 0..12 {
            let mut cycle = cycle.clone();
            match mutation {
                0 => cycle.recipe = None,
                1 => cycle.material_ids.clear(),
                2 => cycle.material_ids.push("third".into()),
                3 => cycle.material_ids[1] = cycle.material_ids[0].clone(),
                4 => cycle.material_ids[1] = "foreign".into(),
                5 => cycle.recipe.as_mut().unwrap().slots.clear(),
                6 => {
                    cycle.recipe.as_mut().unwrap().slots = vec![
                        rpc::OpticalSlot {
                            material: 0,
                            height_mm: 0.2
                        };
                        65
                    ]
                }
                7 => cycle.recipe.as_mut().unwrap().phase_slot = 2,
                8 => cycle.recipe.as_mut().unwrap().origin_z_mm = f64::INFINITY,
                9 => cycle.recipe.as_mut().unwrap().slots[0].material = 2,
                10 => cycle.recipe.as_mut().unwrap().slots[0].height_mm = f64::NAN,
                11 => cycle.recipe.as_mut().unwrap().slots[0].height_mm = 0.1,
                _ => unreachable!(),
            }
            let mut invalid = wire.clone();
            invalid.assignments[0].material = Some(
                rpc::occurrence_material_assignment::Material::LayerCycle(cycle),
            );
            assert!(
                FixedDualJob::try_from(invalid).is_err(),
                "mutation {mutation}"
            );
        }
        for mutation in 0..4 {
            let mut invalid = job.clone();
            let mut recipe = crate::optical::LayerCycle {
                slots: vec![
                    crate::optical::OpticalSlot {
                        material: 0,
                        height_mm: 0.2,
                    },
                    crate::optical::OpticalSlot {
                        material: 1,
                        height_mm: 0.2,
                    },
                ],
                phase_slot: 0,
                origin_z_mm: 0.0,
            };
            match mutation {
                0 => recipe.slots.resize(65, recipe.slots[0]),
                1 => recipe.phase_slot = 2,
                2 => recipe.origin_z_mm = f64::NAN,
                3 => recipe.slots[0].height_mm = 0.1,
                _ => unreachable!(),
            }
            invalid.assignments[0].material = OccurrenceMaterial::LayerCycle {
                recipe,
                material_ids: ["material-0".into(), "material-1".into()],
            };
            assert!(
                rpc::FixedDualJob::try_from(invalid).is_err(),
                "outbound mutation {mutation}"
            );
        }
        let mut invalid = wire;
        invalid.firmware_revision = "unreviewed".into();
        assert!(FixedDualJob::try_from(invalid).is_err());
        let mut invalid = job.clone();
        invalid.tools[0].nozzle_temperature_c = f64::NAN;
        assert!(rpc::FixedDualJob::try_from(invalid).is_err());
        let mut invalid = job;
        invalid.tools[0].material.id = "control\nlabel".into();
        assert!(rpc::FixedDualJob::try_from(invalid).is_err());
        assert_eq!(
            OutputDialect::try_from(rpc::OutputDialect::Marlin2FixedDualGcodeV1).unwrap(),
            OutputDialect::Marlin2FixedDualGcodeV1
        );
        assert!(OutputDialect::try_from(rpc::OutputDialect::Unspecified).is_err());
    }

    fn accounting() -> FixedDualVerification {
        FixedDualVerification {
            selection_count: 2,
            tools: std::array::from_fn(|index| RoutedToolAccounting {
                tool: index as u8,
                material_id: format!("material-{index}"),
                model_deposition_segments: 1,
                model_filament_length_mm: 1.0,
                model_volume_mm3: 2.0,
                waste_deposition_segments: 1,
                waste_filament_length_mm: 0.5,
                waste_volume_mm3: 1.0,
                outstanding_retraction_mm: 1.0,
            }),
        }
    }

    #[test]
    fn waste_only_accounting_is_strict_in_both_wire_directions() {
        let mut value = accounting().tools[0].clone();
        value.model_deposition_segments = 0;
        value.model_filament_length_mm = 0.0;
        value.model_volume_mm3 = 0.0;
        let wire = rpc::RoutedToolAccounting::try_from(value.clone()).unwrap();
        assert_eq!(RoutedToolAccounting::try_from(wire).unwrap(), value);
        for field in 0..4 {
            let mut bad = value.clone();
            match field {
                0 => bad.model_volume_mm3 = 1.0,
                1 => bad.model_filament_length_mm = 1.0,
                2 => bad.model_deposition_segments = 1,
                _ => bad.waste_deposition_segments = 0,
            }
            assert!(rpc::RoutedToolAccounting::try_from(bad).is_err());
        }
    }

    #[test]
    fn routing_accounting_round_trip_rejects_missing_reordered_and_overflowing_tools() {
        let accounting = accounting();
        let wire = rpc::FixedDualVerification::try_from(accounting.clone()).unwrap();
        assert_eq!(
            FixedDualVerification::try_from(wire.clone()).unwrap(),
            accounting
        );
        for count in [0, 1, 3] {
            let mut invalid = wire.clone();
            invalid.tools = vec![wire.tools[0].clone(); count];
            assert!(FixedDualVerification::try_from(invalid).is_err());
        }
        let mut invalid = wire.clone();
        invalid.tools.swap(0, 1);
        assert!(FixedDualVerification::try_from(invalid).is_err());
        for tool in [2, 256, u32::MAX] {
            let mut invalid = wire.clone();
            invalid.tools[0].tool = tool;
            assert!(FixedDualVerification::try_from(invalid).is_err());
        }
        let mut invalid = wire.clone();
        invalid.tools[0].waste_volume_mm3 = f64::NAN;
        assert!(FixedDualVerification::try_from(invalid).is_err());
        let mut invalid = accounting;
        invalid.tools[0].model_deposition_segments = u32::MAX;
        assert!(rpc::FixedDualVerification::try_from(invalid).is_err());
    }
}

#[cfg(test)]
mod routed_report_wire_tests {
    use super::*;

    #[test]
    fn report_and_summary_preserve_typed_routing_and_reject_inconsistent_totals() {
        let routing = FixedDualVerification {
            selection_count: 2,
            tools: std::array::from_fn(|index| RoutedToolAccounting {
                tool: index as u8,
                material_id: format!("material-{index}"),
                model_deposition_segments: 1,
                model_filament_length_mm: 1.0,
                model_volume_mm3: 2.0,
                waste_deposition_segments: 1,
                waste_filament_length_mm: 0.5,
                waste_volume_mm3: 1.0,
                outstanding_retraction_mm: 1.0,
            }),
        };
        let report = VerificationReport {
            job_time: None,
            layer_height: crate::manufacturing::LayerHeightAssessment {
                policy: crate::manufacturing::LayerHeightPolicy::ProtectedMaximum,
                requested_mm: 0.2,
                selected_mm: 0.2,
                reason: crate::manufacturing::LayerHeightReason::Requested,
                realized_min_mm: 0.2,
                realized_max_mm: 0.2,
                layer_count: 1,
                differing_layer_count: 0,
                first_differing_layer: None,
            },
            verified: true,
            coverage: vec!["decoded route".into()],
            limitations: vec!["software only".into()],
            deposition_segments: 2,
            travel_segments: 2,
            deposited_volume_mm3: 4.0,
            filament_length_mm: 2.0,
            max_position_error_mm: 0.0,
            max_extrusion_error_mm: 0.0,
            lifecycle_motion_count: 2,
            priming_filament_length_mm: 1.0,
            support_deposition_segments: 0,
            support_deposited_volume_mm3: 0.0,
            support_filament_length_mm: 0.0,
            adhesion_deposition_segments: 0,
            adhesion_filament_length_mm: 0.0,
            retraction_count: 2,
            retracted_filament_mm: 2.0,
            routing: Some(routing.clone()),
            flow_limited_segments: 0,
            cooling_slowed_layers: 0,
            minimum_cooling_scale: 1.0,
            estimated_seconds: None,
            ams: None,
        };
        let wire = rpc::VerificationReport::try_from(report.clone()).unwrap();
        assert_eq!(VerificationReport::try_from(wire.clone()).unwrap(), report);
        let mut invalid = wire.clone();
        invalid.routing = None;
        assert!(VerificationReport::try_from(invalid).is_err());
        let mut invalid = wire;
        invalid.routing.as_mut().unwrap().tools[0].model_volume_mm3 += 1.0;
        assert!(VerificationReport::try_from(invalid).is_err());

        let summary = ManufacturingSummary {
            layer_height: crate::manufacturing::LayerHeightAssessment {
                policy: crate::manufacturing::LayerHeightPolicy::ProtectedMaximum,
                requested_mm: 0.2,
                selected_mm: 0.2,
                reason: crate::manufacturing::LayerHeightReason::Requested,
                realized_min_mm: 0.2,
                realized_max_mm: 0.2,
                layer_count: 1,
                differing_layer_count: 0,
                first_differing_layer: None,
            },
            layers: 1,
            paths: 2,
            deposition_segments: 2,
            deposited_volume_mm3: 4.0,
            filament_length_mm: 2.0,
            software_only: true,
            support_deposition_segments: 0,
            support_deposited_volume_mm3: 0.0,
            support_filament_length_mm: 0.0,
            adhesion_deposition_segments: 0,
            adhesion_filament_length_mm: 0.0,
            surface_resolution: SurfaceResolutionTotals::empty(),
            native_geometry: NativeGeometryCoverageSummary {
                requested_shape_error_mm: 0.02,
                achieved_shape_error_mm: 0.001,
                height_merge_mm: 0.0025,
                height_analysis_count: 1,
                slab_count: 1,
                certified_layer_count: 1,
                event_count: 0,
                geometry_work: 1,
                evidence: PreflightEvidence::Certified,
                source_feature_coverage: NativeFeatureCoverageSummary {
                    disjoint_source_layer_count: 1,
                    invariant_source_union_layer_count: 0,
                    native_interface_complex_layer_count: 0,
                    owned_critical_slab_count: 0,
                },
                skin_coverage: SkinCoverageScope::ScheduledMaterialDistance,
                support_clearance: SupportClearanceScope::ContinuousTargetOuterOccupancy,
            },
            process_resolution: vec![],
            routing: Some(routing),
        };
        let wire = rpc::ManufacturingSummary::try_from(summary.clone()).unwrap();
        assert_eq!(
            ManufacturingSummary::try_from(wire.clone()).unwrap(),
            summary
        );
        let mut invalid = wire;
        invalid.routing.as_mut().unwrap().tools[0].model_deposition_segments += 1;
        assert!(ManufacturingSummary::try_from(invalid).is_err());
        let mut invalid = summary;
        invalid.routing.as_mut().unwrap().tools[0].waste_filament_length_mm = f64::INFINITY;
        assert!(rpc::ManufacturingSummary::try_from(invalid).is_err());
    }
}

impl TryFrom<rpc::SurfaceColorConstruction> for SurfaceColorConstruction {
    type Error = String;
    fn try_from(value: rpc::SurfaceColorConstruction) -> Result<Self, String> {
        if value.faces.is_empty() || value.faces.len() > MAX_SURFACE_COLOR_FACES {
            return Err("surface construction face limit exceeded".into());
        }
        let shell = match required(value.shell, "surface shell material")? {
            rpc::surface_color_construction::Shell::Uniform(v) => OccurrenceMaterial::Uniform {
                material_id: v.material_id,
            },
            rpc::surface_color_construction::Shell::LayerCycle(v) => {
                OccurrenceMaterial::LayerCycle {
                    recipe: required(v.recipe, "surface shell cycle")?.try_into()?,
                    material_ids: v
                        .material_ids
                        .try_into()
                        .map_err(|_| "surface cycle needs two materials")?,
                }
            }
        };
        Ok(Self {
            occurrence_id: OccurrenceId::new(value.occurrence_id).map_err(|e| e.to_string())?,
            definition_id: DefinitionId::parse(value.definition_id).map_err(|e| e.to_string())?,
            source_hash: SourceHash::parse(value.source_hash).map_err(|e| e.to_string())?,
            faces: value
                .faces
                .into_iter()
                .map(|v| {
                    Ok(SurfaceColorFace {
                        mask: v.mask.map(|m| SurfaceColorMask {
                            min_u_mm: m.min_u_mm,
                            max_u_mm: m.max_u_mm,
                        }),
                        face_id: crate::geometry::FaceId::parse(v.face_id)
                            .map_err(|e| e.to_string())?,
                        skin_depth_mm: v.skin_depth_mm,
                        backing_depth_mm: v.backing_depth_mm,
                    })
                })
                .collect::<Result<_, String>>()?,
            shell,
            white_material_id: value.white_material_id,
            optical_origin: value.optical_origin.map(TryInto::try_into).transpose()?,
        })
    }
}
impl TryFrom<SurfaceColorConstruction> for rpc::SurfaceColorConstruction {
    type Error = String;
    fn try_from(value: SurfaceColorConstruction) -> Result<Self, String> {
        let shell = match value.shell {
            OccurrenceMaterial::Uniform { material_id } => {
                rpc::surface_color_construction::Shell::Uniform(rpc::UniformOccurrenceMaterial {
                    material_id,
                })
            }
            OccurrenceMaterial::LayerCycle {
                recipe,
                material_ids,
            } => rpc::surface_color_construction::Shell::LayerCycle(
                rpc::LayerCycleOccurrenceMaterial {
                    recipe: Some((&recipe).try_into()?),
                    material_ids: material_ids.into(),
                },
            ),
        };
        Ok(Self {
            occurrence_id: value.occurrence_id.get(),
            definition_id: value.definition_id.into(),
            source_hash: value.source_hash.into(),
            faces: value
                .faces
                .into_iter()
                .map(|v| rpc::SurfaceColorFace {
                    mask: v.mask.map(|m| rpc::SurfaceColorMask {
                        min_u_mm: m.min_u_mm,
                        max_u_mm: m.max_u_mm,
                    }),
                    face_id: v.face_id.into(),
                    skin_depth_mm: v.skin_depth_mm,
                    backing_depth_mm: v.backing_depth_mm,
                })
                .collect(),
            shell: Some(shell),
            white_material_id: value.white_material_id,
            optical_origin: value.optical_origin.map(TryInto::try_into).transpose()?,
        })
    }
}

impl TryFrom<i32> for MaterialFillerKind {
    type Error = String;
    fn try_from(value: i32) -> Result<Self, String> {
        match value {
            1 => Ok(Self::CarbonFiber),
            2 => Ok(Self::GlassFiber),
            _ => Err("unknown MaterialFillerKind".into()),
        }
    }
}

impl TryFrom<i32> for MaterialProfileSourceKind {
    type Error = String;
    fn try_from(value: i32) -> Result<Self, String> {
        match value {
            1 => Ok(Self::SyntheticTest),
            2 => Ok(Self::ImportedRecommendation),
            3 => Ok(Self::OperatorDeclaration),
            _ => Err("unknown MaterialProfileSourceKind".into()),
        }
    }
}

impl TryFrom<rpc::MaterialDefinition> for MaterialDefinition {
    type Error = String;
    fn try_from(value: rpc::MaterialDefinition) -> Result<Self, String> {
        valid(
            Self {
                id: value.id,
                revision: value.revision,
                manufacturer: value.manufacturer,
                product: value.product,
                polymer_family: value.polymer_family,
                filler: value.filler.map(TryInto::try_into).transpose()?,
                filament_diameter_mm: value.filament_diameter_mm,
                requires_abrasion_resistant_nozzle: required(
                    value.requires_abrasion_resistant_nozzle,
                    "requires_abrasion_resistant_nozzle",
                )?,
            },
            Self::validate,
        )
    }
}
impl TryFrom<MaterialDefinition> for rpc::MaterialDefinition {
    type Error = String;
    fn try_from(value: MaterialDefinition) -> Result<Self, String> {
        value.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            id: value.id,
            revision: value.revision,
            manufacturer: value.manufacturer,
            product: value.product,
            polymer_family: value.polymer_family,
            filler: value.filler.map(TryInto::try_into).transpose()?,
            filament_diameter_mm: value.filament_diameter_mm,
            requires_abrasion_resistant_nozzle: Some(value.requires_abrasion_resistant_nozzle),
        })
    }
}

impl TryFrom<rpc::MaterialFiller> for MaterialFiller {
    type Error = String;
    fn try_from(value: rpc::MaterialFiller) -> Result<Self, String> {
        valid(
            Self {
                kind: MaterialFillerKind::try_from(value.kind)?,
                mass_fraction: value.mass_fraction,
            },
            Self::validate,
        )
    }
}
impl TryFrom<MaterialFiller> for rpc::MaterialFiller {
    type Error = String;
    fn try_from(value: MaterialFiller) -> Result<Self, String> {
        value.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            kind: match value.kind {
                MaterialFillerKind::CarbonFiber => 1,
                MaterialFillerKind::GlassFiber => 2,
            },
            mass_fraction: value.mass_fraction,
        })
    }
}

impl TryFrom<rpc::MaterialToolSetup> for MaterialToolSetup {
    type Error = String;
    fn try_from(value: rpc::MaterialToolSetup) -> Result<Self, String> {
        valid(
            Self {
                hotend_id: value.hotend_id,

                nozzle_material: value.nozzle_material,
                abrasion_resistant_nozzle: required(
                    value.abrasion_resistant_nozzle,
                    "abrasion_resistant_nozzle",
                )?,
                cooling_configuration_id: value.cooling_configuration_id,
                extruder_drive: drive_from_rpc(value.extruder_drive)?,
            },
            Self::validate,
        )
    }
}
impl TryFrom<MaterialToolSetup> for rpc::MaterialToolSetup {
    type Error = String;
    fn try_from(value: MaterialToolSetup) -> Result<Self, String> {
        value.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            hotend_id: value.hotend_id,

            nozzle_material: value.nozzle_material,
            abrasion_resistant_nozzle: Some(value.abrasion_resistant_nozzle),
            cooling_configuration_id: value.cooling_configuration_id,
            extruder_drive: drive_to_rpc(value.extruder_drive),
        })
    }
}

impl TryFrom<rpc::MaterialProfileSource> for MaterialProfileSource {
    type Error = String;
    fn try_from(value: rpc::MaterialProfileSource) -> Result<Self, String> {
        valid(
            Self {
                kind: MaterialProfileSourceKind::try_from(value.kind)?,
                source_id: value.source_id,
                source_revision: value.source_revision,
            },
            Self::validate,
        )
    }
}
impl TryFrom<MaterialProfileSource> for rpc::MaterialProfileSource {
    type Error = String;
    fn try_from(value: MaterialProfileSource) -> Result<Self, String> {
        value.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            kind: match value.kind {
                MaterialProfileSourceKind::SyntheticTest => 1,
                MaterialProfileSourceKind::ImportedRecommendation => 2,
                MaterialProfileSourceKind::OperatorDeclaration => 3,
            },
            source_id: value.source_id,
            source_revision: value.source_revision,
        })
    }
}

impl TryFrom<rpc::MaterialProcessProfile> for MaterialProcessProfile {
    type Error = String;
    fn try_from(value: rpc::MaterialProcessProfile) -> Result<Self, String> {
        valid(
            Self {
                hotend_id: value.hotend_id,
                nozzle_material: value.nozzle_material,

                id: value.id,
                revision: value.revision,
                material: required(value.material, "material")?.try_into()?,
                nozzle_diameter_mm: value.nozzle_diameter_mm,
                cooling_configuration_id: value.cooling_configuration_id,
                deposition_limits: required(value.deposition_limits, "deposition_limits")?
                    .try_into()?,
                nozzle_temperature_c: value.nozzle_temperature_c,
                bed_temperature_c: value.bed_temperature_c,
                print_speed_mm_s: value.print_speed_mm_s,
                flow_multiplier: value.flow_multiplier,
                max_volumetric_flow_mm3_s: value.max_volumetric_flow_mm3_s,
                process: required(value.process, "process")?.try_into()?,
                source: required(value.source, "source")?.try_into()?,
                first_layer_nozzle_temperature_c: value.first_layer_nozzle_temperature_c,
                first_layer_bed_temperature_c: value.first_layer_bed_temperature_c,
                standby_nozzle_temperature_c: value.standby_nozzle_temperature_c,
                requires_heated_bed: value.requires_heated_bed,
                bowden_retraction: required(value.bowden_retraction, "bowden retraction")?
                    .try_into()?,
            },
            Self::validate,
        )
    }
}
impl TryFrom<MaterialProcessProfile> for rpc::MaterialProcessProfile {
    type Error = String;
    fn try_from(value: MaterialProcessProfile) -> Result<Self, String> {
        value.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            hotend_id: value.hotend_id,
            nozzle_material: value.nozzle_material,

            id: value.id,
            revision: value.revision,
            material: Some(value.material.try_into()?),
            nozzle_diameter_mm: value.nozzle_diameter_mm,
            cooling_configuration_id: value.cooling_configuration_id,
            deposition_limits: Some(value.deposition_limits.try_into()?),
            nozzle_temperature_c: value.nozzle_temperature_c,
            bed_temperature_c: value.bed_temperature_c,
            print_speed_mm_s: value.print_speed_mm_s,
            flow_multiplier: value.flow_multiplier,
            max_volumetric_flow_mm3_s: value.max_volumetric_flow_mm3_s,
            process: Some(value.process.try_into()?),
            source: Some(value.source.try_into()?),
            first_layer_nozzle_temperature_c: value.first_layer_nozzle_temperature_c,
            first_layer_bed_temperature_c: value.first_layer_bed_temperature_c,
            standby_nozzle_temperature_c: value.standby_nozzle_temperature_c,
            requires_heated_bed: value.requires_heated_bed,
            bowden_retraction: Some(value.bowden_retraction.try_into()?),
        })
    }
}

impl TryFrom<rpc::MaterialProfileOverrides> for MaterialProfileOverrides {
    type Error = String;
    fn try_from(value: rpc::MaterialProfileOverrides) -> Result<Self, String> {
        valid(
            Self {
                nozzle_temperature_c: value.nozzle_temperature_c,
                bed_temperature_c: value.bed_temperature_c,
                print_speed_mm_s: value.print_speed_mm_s,
                flow_multiplier: value.flow_multiplier,
                process: value.process.map(TryInto::try_into).transpose()?,
                first_layer_nozzle_temperature_c: value.first_layer_nozzle_temperature_c,
                first_layer_bed_temperature_c: value.first_layer_bed_temperature_c,
            },
            Self::validate,
        )
    }
}
impl TryFrom<MaterialProfileOverrides> for rpc::MaterialProfileOverrides {
    type Error = String;
    fn try_from(value: MaterialProfileOverrides) -> Result<Self, String> {
        value.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            nozzle_temperature_c: value.nozzle_temperature_c,
            bed_temperature_c: value.bed_temperature_c,
            print_speed_mm_s: value.print_speed_mm_s,
            flow_multiplier: value.flow_multiplier,
            process: value.process.map(TryInto::try_into).transpose()?,
            first_layer_nozzle_temperature_c: value.first_layer_nozzle_temperature_c,
            first_layer_bed_temperature_c: value.first_layer_bed_temperature_c,
        })
    }
}

impl TryFrom<rpc::MaterialProfileSelection> for MaterialProfileSelection {
    type Error = String;
    fn try_from(value: rpc::MaterialProfileSelection) -> Result<Self, String> {
        let display_srgb = value
            .display_srgb
            .map(|packed| {
                if packed > 0x00FF_FFFF {
                    return Err("display_srgb exceeds 24-bit RGB range".to_string());
                }
                Ok([
                    ((packed >> 16) & 0xFF) as u8,
                    ((packed >> 8) & 0xFF) as u8,
                    (packed & 0xFF) as u8,
                ])
            })
            .transpose()?;
        valid(
            Self {
                profile: required(value.profile, "profile")?.try_into()?,
                setup: required(value.setup, "setup")?.try_into()?,
                overrides: required(value.overrides, "overrides")?.try_into()?,
                display_srgb,
                cost_per_kg_usd: value.cost_per_kg_usd,
            },
            Self::validate,
        )
    }
}
impl TryFrom<MaterialProfileSelection> for rpc::MaterialProfileSelection {
    type Error = String;
    fn try_from(value: MaterialProfileSelection) -> Result<Self, String> {
        value.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            profile: Some(value.profile.try_into()?),
            setup: Some(value.setup.try_into()?),
            overrides: Some(value.overrides.try_into()?),
            display_srgb: value
                .display_srgb
                .map(|[r, g, b]| (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b)),
            cost_per_kg_usd: value.cost_per_kg_usd,
        })
    }
}

impl TryFrom<rpc::ResolvedMaterialProfile> for ResolvedMaterialProfile {
    type Error = String;
    fn try_from(value: rpc::ResolvedMaterialProfile) -> Result<Self, String> {
        valid(
            Self {
                resolver_version: value.resolver_version,
                selection: required(value.selection, "selection")?.try_into()?,
            },
            Self::validate,
        )
    }
}
impl TryFrom<ResolvedMaterialProfile> for rpc::ResolvedMaterialProfile {
    type Error = String;
    fn try_from(value: ResolvedMaterialProfile) -> Result<Self, String> {
        value.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            resolver_version: value.resolver_version,
            selection: Some(value.selection.try_into()?),
        })
    }
}

impl TryFrom<i32> for MaterialSettingField {
    type Error = String;
    fn try_from(value: i32) -> Result<Self, String> {
        match value {
            1 => Ok(Self::NozzleTemperatureC),
            2 => Ok(Self::BedTemperatureC),
            3 => Ok(Self::PrintSpeedMmS),
            4 => Ok(Self::FilamentDiameterMm),
            5 => Ok(Self::FlowMultiplier),
            6 => Ok(Self::MaxVolumetricFlowMm3S),
            7 => Ok(Self::FirstLayerSpeedFactor),
            8 => Ok(Self::FirstLayerFlowFactor),
            9 => Ok(Self::FanFirstLayers),
            10 => Ok(Self::FanAfterFirstLayers),
            11 => Ok(Self::BridgeSpeedFactor),
            12 => Ok(Self::BridgeFlowFactor),
            13 => Ok(Self::BridgeFanPwm),
            14 => Ok(Self::MaxBridgeSpanMm),
            15 => Ok(Self::RetractionDistanceMm),
            16 => Ok(Self::RetractionSpeedMmS),
            17 => Ok(Self::RetractionMinimumTravelMm),
            18 => Ok(Self::RetractionZHopMm),
            19 => Ok(Self::MinBeadWidthMm),
            20 => Ok(Self::MaxBeadWidthMm),
            21 => Ok(Self::MinBeadHeightMm),
            22 => Ok(Self::MaxBeadHeightMm),
            _ => Err("unknown MaterialSettingField".into()),
        }
    }
}
impl From<MaterialSettingField> for i32 {
    fn from(value: MaterialSettingField) -> Self {
        match value {
            MaterialSettingField::NozzleTemperatureC => 1,
            MaterialSettingField::BedTemperatureC => 2,
            MaterialSettingField::PrintSpeedMmS => 3,
            MaterialSettingField::FilamentDiameterMm => 4,
            MaterialSettingField::FlowMultiplier => 5,
            MaterialSettingField::MaxVolumetricFlowMm3S => 6,
            MaterialSettingField::FirstLayerSpeedFactor => 7,
            MaterialSettingField::FirstLayerFlowFactor => 8,
            MaterialSettingField::FanFirstLayers => 9,
            MaterialSettingField::FanAfterFirstLayers => 10,
            MaterialSettingField::BridgeSpeedFactor => 11,
            MaterialSettingField::BridgeFlowFactor => 12,
            MaterialSettingField::BridgeFanPwm => 13,
            MaterialSettingField::MaxBridgeSpanMm => 14,
            MaterialSettingField::RetractionDistanceMm => 15,
            MaterialSettingField::RetractionSpeedMmS => 16,
            MaterialSettingField::RetractionMinimumTravelMm => 17,
            MaterialSettingField::RetractionZHopMm => 18,
            MaterialSettingField::MinBeadWidthMm => 19,
            MaterialSettingField::MaxBeadWidthMm => 20,
            MaterialSettingField::MinBeadHeightMm => 21,
            MaterialSettingField::MaxBeadHeightMm => 22,
        }
    }
}

impl TryFrom<i32> for MaterialValueOrigin {
    type Error = String;
    fn try_from(value: i32) -> Result<Self, String> {
        match value {
            1 => Ok(Self::CurrentIntent),
            2 => Ok(Self::SelectedProfile),
            3 => Ok(Self::ExplicitOverride),
            4 => Ok(Self::MachineLimit),
            5 => Ok(Self::MaterialLimit),
            6 => Ok(Self::SharedLimit),
            _ => Err("unknown MaterialValueOrigin".into()),
        }
    }
}
impl From<MaterialValueOrigin> for i32 {
    fn from(value: MaterialValueOrigin) -> Self {
        match value {
            MaterialValueOrigin::CurrentIntent => 1,
            MaterialValueOrigin::SelectedProfile => 2,
            MaterialValueOrigin::ExplicitOverride => 3,
            MaterialValueOrigin::MachineLimit => 4,
            MaterialValueOrigin::MaterialLimit => 5,
            MaterialValueOrigin::SharedLimit => 6,
        }
    }
}

impl TryFrom<i32> for MaterialCompatibilityCode {
    type Error = String;
    fn try_from(value: i32) -> Result<Self, String> {
        match value {
            2 => Ok(Self::NozzleMismatch),
            3 => Ok(Self::SetupMismatch),
            4 => Ok(Self::AbrasionRequirement),
            5 => Ok(Self::ProcessConstraints),
            _ => Err("unknown MaterialCompatibilityCode".into()),
        }
    }
}
impl From<MaterialCompatibilityCode> for i32 {
    fn from(value: MaterialCompatibilityCode) -> Self {
        match value {
            MaterialCompatibilityCode::NozzleMismatch => 2,
            MaterialCompatibilityCode::SetupMismatch => 3,
            MaterialCompatibilityCode::AbrasionRequirement => 4,
            MaterialCompatibilityCode::ProcessConstraints => 5,
        }
    }
}

impl TryFrom<rpc::MaterialCatalog> for MaterialCatalog {
    type Error = String;
    fn try_from(value: rpc::MaterialCatalog) -> Result<Self, String> {
        valid(
            Self {
                setup: required(value.setup, "material catalog setup")?.try_into()?,
                profiles: value
                    .profiles
                    .into_iter()
                    .map(TryInto::try_into)
                    .collect::<Result<_, _>>()?,
            },
            Self::validate,
        )
    }
}
impl TryFrom<MaterialCatalog> for rpc::MaterialCatalog {
    type Error = String;
    fn try_from(value: MaterialCatalog) -> Result<Self, String> {
        value.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            setup: Some(value.setup.try_into()?),
            profiles: value
                .profiles
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
        })
    }
}

impl TryFrom<rpc::MaterialReviewRequest> for MaterialReviewRequest {
    type Error = String;
    fn try_from(value: rpc::MaterialReviewRequest) -> Result<Self, String> {
        valid(
            Self {
                catalog: value.catalog.map(TryInto::try_into).transpose()?,
                query: value.query,
                offset: value.offset,
            },
            Self::validate,
        )
    }
}
impl TryFrom<MaterialReviewRequest> for rpc::MaterialReviewRequest {
    type Error = String;
    fn try_from(value: MaterialReviewRequest) -> Result<Self, String> {
        value.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            catalog: value.catalog.map(TryInto::try_into).transpose()?,
            query: value.query,
            offset: value.offset,
        })
    }
}

impl TryFrom<rpc::MaterialCompatibilityIssue> for MaterialCompatibilityIssue {
    type Error = String;
    fn try_from(value: rpc::MaterialCompatibilityIssue) -> Result<Self, String> {
        Ok(Self {
            code: value.code.try_into()?,
            message: value.message,
        })
    }
}
impl TryFrom<MaterialCompatibilityIssue> for rpc::MaterialCompatibilityIssue {
    type Error = String;
    fn try_from(value: MaterialCompatibilityIssue) -> Result<Self, String> {
        Ok(Self {
            code: value.code.into(),
            message: value.message,
        })
    }
}

impl TryFrom<rpc::MaterialSettingReview> for MaterialSettingReview {
    type Error = String;
    fn try_from(value: rpc::MaterialSettingReview) -> Result<Self, String> {
        Ok(Self {
            field: value.field.try_into()?,
            current: value.current,
            proposed: value.proposed,
            current_origin: value.current_origin.try_into()?,
            proposed_origin: value.proposed_origin.try_into()?,
        })
    }
}
impl TryFrom<MaterialSettingReview> for rpc::MaterialSettingReview {
    type Error = String;
    fn try_from(value: MaterialSettingReview) -> Result<Self, String> {
        Ok(Self {
            field: value.field.into(),
            current: value.current,
            proposed: value.proposed,
            current_origin: value.current_origin.into(),
            proposed_origin: value.proposed_origin.into(),
        })
    }
}

impl TryFrom<rpc::MaterialReviewReport> for MaterialReviewReport {
    type Error = String;
    fn try_from(value: rpc::MaterialReviewReport) -> Result<Self, String> {
        valid(
            Self {
                input_revision: ProjectRevision(value.input_revision),
                query: value.query,
                offset: value.offset,
                catalog_profiles: value.catalog_profiles,
                matching_profiles: value.matching_profiles,
                candidates: value
                    .candidates
                    .into_iter()
                    .map(TryInto::try_into)
                    .collect::<Result<_, _>>()?,
            },
            Self::validate,
        )
    }
}
impl TryFrom<MaterialReviewReport> for rpc::MaterialReviewReport {
    type Error = String;
    fn try_from(value: MaterialReviewReport) -> Result<Self, String> {
        value.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            input_revision: value.input_revision.get(),
            query: value.query,
            offset: value.offset,
            catalog_profiles: value.catalog_profiles,
            matching_profiles: value.matching_profiles,
            candidates: value
                .candidates
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
        })
    }
}

impl TryFrom<rpc::MaterialCandidateReview> for MaterialCandidateReview {
    type Error = String;
    fn try_from(value: rpc::MaterialCandidateReview) -> Result<Self, String> {
        Ok(Self {
            selection: MaterialProfileSelection {
                profile: required(value.profile, "candidate profile")?.try_into()?,
                setup: required(value.setup, "candidate setup")?.try_into()?,
                overrides: required(value.overrides, "candidate overrides")?.try_into()?,
                display_srgb: None,
                cost_per_kg_usd: None,
            },
            issues: value
                .issues
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
            input_changed: value.input_changed,
            settings: value
                .settings
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
        })
    }
}
impl TryFrom<MaterialCandidateReview> for rpc::MaterialCandidateReview {
    type Error = String;
    fn try_from(value: MaterialCandidateReview) -> Result<Self, String> {
        Ok(Self {
            profile: Some(value.selection.profile.try_into()?),
            setup: Some(value.selection.setup.try_into()?),
            overrides: Some(value.selection.overrides.try_into()?),
            issues: value
                .issues
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
            input_changed: value.input_changed,
            settings: value
                .settings
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
        })
    }
}

pub(super) fn drive_to_rpc(drive: ExtruderDrive) -> i32 {
    (match drive {
        ExtruderDrive::DirectDrive => rpc::ExtruderDrive::DirectDrive,
        ExtruderDrive::Bowden => rpc::ExtruderDrive::Bowden,
    }) as i32
}
pub(super) fn drive_from_rpc(value: i32) -> Result<ExtruderDrive, String> {
    match rpc::ExtruderDrive::try_from(value) {
        Ok(rpc::ExtruderDrive::DirectDrive) => Ok(ExtruderDrive::DirectDrive),
        Ok(rpc::ExtruderDrive::Bowden) => Ok(ExtruderDrive::Bowden),
        _ => Err("unknown extruder drive".into()),
    }
}
