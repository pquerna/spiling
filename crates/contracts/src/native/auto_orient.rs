// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

//! Protobuf wire adapters for multi-option Auto-Orient proposals.

use super::{request_id, required, session_parent};
use crate::{geometry::*, project::ProjectRevision, rpc};

pub(super) fn goal_from_i32(value: i32) -> Result<OrientationGoal, String> {
    match rpc::OrientationGoal::try_from(value).map_err(|_| "unknown orientation goal")? {
        rpc::OrientationGoal::Unspecified => Err("orientation goal is unspecified".into()),
        rpc::OrientationGoal::LeastSupport => Ok(OrientationGoal::LeastSupport),
        rpc::OrientationGoal::Fastest => Ok(OrientationGoal::Fastest),
        rpc::OrientationGoal::BestCosmeticSurface => Ok(OrientationGoal::BestCosmeticSurface),
        rpc::OrientationGoal::StrongestLoadAxis => Ok(OrientationGoal::StrongestLoadAxis),
    }
}

pub(super) fn goal_to_i32(goal: OrientationGoal) -> i32 {
    match goal {
        OrientationGoal::LeastSupport => rpc::OrientationGoal::LeastSupport as i32,
        OrientationGoal::Fastest => rpc::OrientationGoal::Fastest as i32,
        OrientationGoal::BestCosmeticSurface => rpc::OrientationGoal::BestCosmeticSurface as i32,
        OrientationGoal::StrongestLoadAxis => rpc::OrientationGoal::StrongestLoadAxis as i32,
    }
}

pub(super) fn vec3_from_wire(v: rpc::Vec3) -> Result<[f64; 3], String> {
    let arr = [v.x, v.y, v.z];
    if !arr.iter().all(|c| c.is_finite()) {
        return Err("non-finite vector component".into());
    }
    Ok(arr)
}

pub(super) fn vec3_to_wire(v: [f64; 3]) -> Result<rpc::Vec3, String> {
    if !v.iter().all(|c| c.is_finite()) {
        return Err("non-finite vector component".into());
    }
    Ok(rpc::Vec3 {
        x: v[0],
        y: v[1],
        z: v[2],
    })
}

impl TryFrom<rpc::ProposeOrientationsRequest> for GeometryCommand {
    type Error = String;
    fn try_from(value: rpc::ProposeOrientationsRequest) -> Result<Self, String> {
        request_id(&value.request_id)?;
        Ok(Self::ProposeOrientations {
            session_id: session_parent(&value.parent)?,
            base_revision: SceneRevision(value.base_revision),
            project_revision: ProjectRevision(value.project_revision),
            occurrence_id: OccurrenceId::new(value.occurrence_id)
                .map_err(|error| error.to_string())?,
            load_axis_local: value.load_axis_local.map(vec3_from_wire).transpose()?,
        })
    }
}

impl TryFrom<rpc::OrientationProposal> for OrientationProposal {
    type Error = String;
    fn try_from(value: rpc::OrientationProposal) -> Result<Self, String> {
        let q = required(value.rotation_xyzw, "rotation_xyzw")?;
        let rotation_xyzw = [q.x, q.y, q.z, q.w];
        if !rotation_xyzw.iter().all(|c| c.is_finite())
            || !value.overhang_area_mm2.is_finite()
            || !value.bed_contact_area_mm2.is_finite()
            || !value.height_mm.is_finite()
            || value.z_load_alignment.is_some_and(|a| !a.is_finite())
        {
            return Err("orientation proposal contains non-finite numeric fields".into());
        }
        Ok(Self {
            goal: goal_from_i32(value.goal)?,
            rotation_xyzw,
            fits_bed: value.fits_bed,
            estimated_layers: value.estimated_layers,
            overhang_area_mm2: value.overhang_area_mm2,
            bed_contact_area_mm2: value.bed_contact_area_mm2,
            height_mm: value.height_mm,
            z_load_alignment: value.z_load_alignment,
        })
    }
}

impl TryFrom<OrientationProposal> for rpc::OrientationProposal {
    type Error = String;
    fn try_from(value: OrientationProposal) -> Result<Self, String> {
        if !value.rotation_xyzw.iter().all(|c| c.is_finite())
            || !value.overhang_area_mm2.is_finite()
            || !value.bed_contact_area_mm2.is_finite()
            || !value.height_mm.is_finite()
            || value.z_load_alignment.is_some_and(|a| !a.is_finite())
        {
            return Err("orientation proposal contains non-finite numeric fields".into());
        }
        Ok(Self {
            goal: goal_to_i32(value.goal),
            rotation_xyzw: Some(rpc::Quaternion {
                x: value.rotation_xyzw[0],
                y: value.rotation_xyzw[1],
                z: value.rotation_xyzw[2],
                w: value.rotation_xyzw[3],
            }),
            fits_bed: value.fits_bed,
            estimated_layers: value.estimated_layers,
            overhang_area_mm2: value.overhang_area_mm2,
            bed_contact_area_mm2: value.bed_contact_area_mm2,
            height_mm: value.height_mm,
            z_load_alignment: value.z_load_alignment,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orientation_proposals_roundtrip_all_goals() {
        for goal in [
            OrientationGoal::LeastSupport,
            OrientationGoal::Fastest,
            OrientationGoal::BestCosmeticSurface,
            OrientationGoal::StrongestLoadAxis,
        ] {
            let proposal = OrientationProposal {
                goal,
                rotation_xyzw: [0.0, 0.0, 0.0, 1.0],
                fits_bed: true,
                estimated_layers: 42,
                overhang_area_mm2: 12.5,
                bed_contact_area_mm2: 150.0,
                height_mm: 8.4,
                z_load_alignment: Some(0.05),
            };
            let wire = rpc::OrientationProposal::try_from(proposal).unwrap();
            assert_eq!(OrientationProposal::try_from(wire).unwrap(), proposal);
        }
    }
}
