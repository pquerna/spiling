// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

//! Protobuf wire adapters for CAD revision reload (`v1 -> v2`) requests and
//! geometric face correspondence diffs.

use super::{request_id, required, session_parent};
use crate::{geometry::*, project::ProjectRevision, rpc};

fn checked<T, E: std::fmt::Display>(result: Result<T, E>) -> Result<T, String> {
    result.map_err(|error| error.to_string())
}

impl TryFrom<rpc::ReloadDefinitionRequest> for GeometryCommand {
    type Error = String;
    fn try_from(value: rpc::ReloadDefinitionRequest) -> Result<Self, String> {
        request_id(&value.request_id)?;
        let options = required(value.options, "options")?;
        Ok(Self::ReloadDefinition {
            session_id: session_parent(&value.parent)?,
            base_revision: SceneRevision(value.base_revision),
            project_revision: ProjectRevision(value.project_revision),
            definition_id: checked(DefinitionId::parse(value.definition_id))?,
            source: required(value.source, "source")?.try_into()?,
            options: ModelImportOptions {
                stl_unit: options.stl_unit.map(|v| v.try_into()).transpose()?,
                source_plate: options.source_plate,
                repair_mesh: options.repair_mesh,
            },
            display: SourceDisplayDemand::try_from(value.display)?,
            preview_only: value.preview_only,
            confirm_ambiguous: value.confirm_ambiguous,
        })
    }
}

impl TryFrom<rpc::FaceCorrespondence> for FaceCorrespondence {
    type Error = String;
    fn try_from(value: rpc::FaceCorrespondence) -> Result<Self, String> {
        let old_face_id = checked(FaceId::parse(value.old_face_id))?;
        let status = match required(value.status, "face correspondence status")? {
            rpc::face_correspondence::Status::Preserved(p) => {
                if !p.confidence.is_finite() || !(0.0..=1.0).contains(&p.confidence) {
                    return Err("face correspondence confidence must be finite in [0, 1]".into());
                }
                FaceMatchStatus::Preserved {
                    new_face_id: checked(FaceId::parse(p.new_face_id))?,
                    confidence: p.confidence,
                }
            }
            rpc::face_correspondence::Status::NeedsConfirm(c) => FaceMatchStatus::NeedsConfirm {
                candidate_face_id: checked(FaceId::parse(c.candidate_face_id))?,
                reason: c.reason,
            },
            rpc::face_correspondence::Status::Removed(r) => {
                FaceMatchStatus::Removed { reason: r.reason }
            }
        };
        Ok(Self {
            old_face_id,
            status,
        })
    }
}

impl TryFrom<FaceCorrespondence> for rpc::FaceCorrespondence {
    type Error = String;
    fn try_from(value: FaceCorrespondence) -> Result<Self, String> {
        let status = match value.status {
            FaceMatchStatus::Preserved {
                new_face_id,
                confidence,
            } => {
                if !confidence.is_finite() || !(0.0..=1.0).contains(&confidence) {
                    return Err("face correspondence confidence must be finite in [0, 1]".into());
                }
                rpc::face_correspondence::Status::Preserved(rpc::FaceMatchPreserved {
                    new_face_id: new_face_id.into(),
                    confidence,
                })
            }
            FaceMatchStatus::NeedsConfirm {
                candidate_face_id,
                reason,
            } => rpc::face_correspondence::Status::NeedsConfirm(rpc::FaceMatchNeedsConfirm {
                candidate_face_id: candidate_face_id.into(),
                reason,
            }),
            FaceMatchStatus::Removed { reason } => {
                rpc::face_correspondence::Status::Removed(rpc::FaceMatchRemoved { reason })
            }
        };
        Ok(Self {
            old_face_id: value.old_face_id.into(),
            status: Some(status),
        })
    }
}

impl TryFrom<rpc::CadRevisionDiff> for CadRevisionDiff {
    type Error = String;
    fn try_from(value: rpc::CadRevisionDiff) -> Result<Self, String> {
        let correspondences = value
            .correspondences
            .into_iter()
            .map(FaceCorrespondence::try_from)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            old_definition_id: checked(DefinitionId::parse(value.old_definition_id))?,
            new_definition_id: checked(DefinitionId::parse(value.new_definition_id))?,
            correspondences,
            preserved_count: value.preserved_count,
            needs_confirm_count: value.needs_confirm_count,
            removed_count: value.removed_count,
        })
    }
}

impl TryFrom<CadRevisionDiff> for rpc::CadRevisionDiff {
    type Error = String;
    fn try_from(value: CadRevisionDiff) -> Result<Self, String> {
        let correspondences = value
            .correspondences
            .into_iter()
            .map(rpc::FaceCorrespondence::try_from)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            old_definition_id: value.old_definition_id.into(),
            new_definition_id: value.new_definition_id.into(),
            correspondences,
            preserved_count: value.preserved_count,
            needs_confirm_count: value.needs_confirm_count,
            removed_count: value.removed_count,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cad_revision_diff_roundtrips_all_statuses() {
        let diff = CadRevisionDiff {
            old_definition_id: DefinitionId::parse("a".repeat(64)).unwrap(),
            new_definition_id: DefinitionId::parse("b".repeat(64)).unwrap(),
            correspondences: vec![
                FaceCorrespondence {
                    old_face_id: FaceId::from_step_entity(1).unwrap(),
                    status: FaceMatchStatus::Preserved {
                        new_face_id: FaceId::from_step_entity(1).unwrap(),
                        confidence: 0.99,
                    },
                },
                FaceCorrespondence {
                    old_face_id: FaceId::from_step_entity(2).unwrap(),
                    status: FaceMatchStatus::NeedsConfirm {
                        candidate_face_id: FaceId::from_step_entity(9).unwrap(),
                        reason: "shifted 1.5 mm".into(),
                    },
                },
                FaceCorrespondence {
                    old_face_id: FaceId::from_step_entity(3).unwrap(),
                    status: FaceMatchStatus::Removed {
                        reason: "no matching face".into(),
                    },
                },
            ],
            preserved_count: 1,
            needs_confirm_count: 1,
            removed_count: 1,
        };
        let wire = rpc::CadRevisionDiff::try_from(diff.clone()).unwrap();
        assert_eq!(CadRevisionDiff::try_from(wire).unwrap(), diff);
    }
}
