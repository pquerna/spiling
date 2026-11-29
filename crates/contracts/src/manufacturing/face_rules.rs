// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

//! Typed semantic BREP face rules bound to stable `FaceId`s.
//!
//! Each rule compiles directly into existing engine primitives (analytic bore
//! radial compensation, seam exclusion penalty, forced top-skin ironing,
//! support-free reporting, and local perimeter reinforcement) without floating
//! mesh modifier boxes.

use super::{ManufacturingError, bounded_vec, invalid};
use crate::geometry::{FaceId, OccurrenceId};
use serde::{Deserialize, Serialize};
use ts_rs::TS;

pub const MAX_SEMANTIC_FACE_RULES: usize = 64;
pub const MAX_REINFORCE_EXTRA_PERIMETERS: u32 = 6;

/// Semantic dimensional fit classes for vertical cylindrical BREP bores.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BoreFitClass {
    /// Slip / bolt clearance fit (+0.15 mm radial expansion).
    Clearance,
    /// Brass heat-set threaded insert (+0.08 mm radial expansion).
    HeatSetInsert,
    /// Bearing / dowel press fit (-0.05 mm radial interference).
    PressFit,
    /// Explicit radial offset in millimetres (-0.5..=0.5; positive enlarges hole).
    ExactOffset { radial_mm: f64 },
}

impl BoreFitClass {
    pub fn radial_delta_mm(self) -> f64 {
        match self {
            Self::Clearance => 0.15,
            Self::HeatSetInsert => 0.08,
            Self::PressFit => -0.05,
            Self::ExactOffset { radial_mm } => radial_mm,
        }
    }

    pub fn validate(self) -> Result<(), ManufacturingError> {
        if let Self::ExactOffset { radial_mm } = self
            && (!radial_mm.is_finite() || !(-0.5..=0.5).contains(&radial_mm))
        {
            return Err(invalid(
                "exact bore offset requires finite radial_mm in [-0.5, 0.5]",
            ));
        }
        Ok(())
    }
}

/// Semantic manufacturing intent attached directly to a BREP face.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum FaceRuleKind {
    /// Exclude seam placement from this cosmetic face.
    CosmeticNoSeam,
    /// Apply semantic bore fit compensation to a vertical cylindrical bore face.
    BoreFit { class: BoreFitClass },
    /// Keep supports off this face (explicitly reported if an overhang cannot bridge).
    SupportFree,
    /// Force nozzle ironing on horizontal exposed top skins matching this face.
    IronTop,
    /// Locally reinforce walls along this face with extra perimeters (1..=6).
    Reinforce { extra_perimeters: u32 },
}

impl FaceRuleKind {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        match self {
            Self::CosmeticNoSeam | Self::SupportFree | Self::IronTop => Ok(()),
            Self::BoreFit { class } => class.validate(),
            Self::Reinforce { extra_perimeters } => {
                if *extra_perimeters == 0 || *extra_perimeters > MAX_REINFORCE_EXTRA_PERIMETERS {
                    return Err(invalid(
                        "face reinforcement requires extra_perimeters in 1..=6",
                    ));
                }
                Ok(())
            }
        }
    }

    pub fn discriminant_key(&self) -> u8 {
        match self {
            Self::CosmeticNoSeam => 0,
            Self::BoreFit { .. } => 1,
            Self::SupportFree => 2,
            Self::IronTop => 3,
            Self::Reinforce { .. } => 4,
        }
    }
}

/// One semantic manufacturing rule bound to a specific occurrence and BREP face.
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SemanticFaceRule {
    pub occurrence_id: OccurrenceId,
    pub face_id: FaceId,
    pub kind: FaceRuleKind,
}

impl SemanticFaceRule {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        self.kind.validate()
    }
}

pub(super) fn deserialize_face_rules<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Vec<SemanticFaceRule>, D::Error> {
    bounded_vec::<D, SemanticFaceRule, MAX_SEMANTIC_FACE_RULES>(d)
}

pub fn validate_face_rules(rules: &[SemanticFaceRule]) -> Result<(), ManufacturingError> {
    if rules.len() > MAX_SEMANTIC_FACE_RULES {
        return Err(invalid(
            "semantic face rule count exceeds the 64-rule bound",
        ));
    }
    for (idx, rule) in rules.iter().enumerate() {
        rule.validate()?;
        if rules[..idx].iter().any(|other| {
            other.occurrence_id == rule.occurrence_id
                && other.face_id == rule.face_id
                && other.kind.discriminant_key() == rule.kind.discriminant_key()
        }) {
            return Err(invalid(
                "duplicate semantic face rule kind on the same occurrence face",
            ));
        }
    }
    Ok(())
}
