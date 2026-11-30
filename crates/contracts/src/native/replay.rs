// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0

use super::required;
use crate::{
    geometry::SourceHash,
    manufacturing::*,
    project::{ProjectId, ProjectRevision},
    rpc,
};

impl TryFrom<rpc::VerificationOutput> for VerificationOutput {
    type Error = String;
    fn try_from(value: rpc::VerificationOutput) -> Result<Self, String> {
        match value {
            rpc::VerificationOutput::ReportOnly => Ok(Self::ReportOnly),
            rpc::VerificationOutput::ReportAndMotion => Ok(Self::ReportAndMotion),
            rpc::VerificationOutput::ReportAndDeliveryPackage => Ok(Self::ReportAndDeliveryPackage),
            rpc::VerificationOutput::ReportMotionAndDeliveryPackage => {
                Ok(Self::ReportMotionAndDeliveryPackage)
            }
            _ => Err("verification output must be explicitly selected".into()),
        }
    }
}
impl TryFrom<VerificationOutput> for rpc::VerificationOutput {
    type Error = String;
    fn try_from(value: VerificationOutput) -> Result<Self, String> {
        Ok(match value {
            VerificationOutput::ReportOnly => Self::ReportOnly,
            VerificationOutput::ReportAndMotion => Self::ReportAndMotion,
            VerificationOutput::ReportAndDeliveryPackage => Self::ReportAndDeliveryPackage,
            VerificationOutput::ReportMotionAndDeliveryPackage => {
                Self::ReportMotionAndDeliveryPackage
            }
        })
    }
}
impl TryFrom<rpc::ManufacturingInspectionProvenance> for ManufacturingInspectionProvenance {
    type Error = String;
    fn try_from(v: rpc::ManufacturingInspectionProvenance) -> Result<Self, String> {
        let value = Self {
            project_id: ProjectId::parse(v.project_id).map_err(|e| e.to_string())?,
            workflow: required(v.workflow, "inspection workflow")?.try_into()?,
            surface_color: if v.surface_color.len() > MAX_SURFACE_COLOR_FACES {
                return Err("surface inspection table exceeds bound".into());
            } else {
                v.surface_color
                    .into_iter()
                    .map(TryInto::try_into)
                    .collect::<Result<_, String>>()?
            },
            input_revision: ProjectRevision(v.input_revision),
            input_hash: SourceHash::parse(v.input_hash).map_err(|e| e.to_string())?,
            surface_overlays: required(v.surface_overlays, "inspection surface overlays")?
                .try_into()?,
            process_document: required(v.process_document, "inspection process document")?
                .try_into()?,
            kernel: required(v.kernel, "inspection kernel")?.try_into()?,
            planner_version: v.planner_version,
            emitter_version: v.emitter_version,
            verifier_version: v.verifier_version,
        };
        value.validate().map_err(|e| e.to_string())?;
        Ok(value)
    }
}
impl TryFrom<ManufacturingInspectionProvenance> for rpc::ManufacturingInspectionProvenance {
    type Error = String;
    fn try_from(v: ManufacturingInspectionProvenance) -> Result<Self, String> {
        v.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            project_id: v.project_id.as_str().into(),
            workflow: Some(v.workflow.try_into()?),
            surface_color: v
                .surface_color
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, String>>()?,
            input_revision: v.input_revision.get(),
            input_hash: v.input_hash.into(),
            surface_overlays: Some(v.surface_overlays.try_into()?),
            process_document: Some(v.process_document.try_into()?),
            kernel: Some(v.kernel.try_into()?),
            planner_version: v.planner_version,
            emitter_version: v.emitter_version,
            verifier_version: v.verifier_version,
        })
    }
}
impl TryFrom<rpc::ReplayDisplayInfo> for ReplayDisplayInfo {
    type Error = String;
    fn try_from(v: rpc::ReplayDisplayInfo) -> Result<Self, String> {
        let value = Self {
            schema_version: v.schema_version,
            bundle_hash: SourceHash::parse(v.bundle_hash).map_err(|e| e.to_string())?,
            verifier_version: v.verifier_version,
            frame: rpc::PrinterCoordinateFrame::try_from(v.frame)
                .map_err(|_| "unknown replay frame")?
                .try_into()?,
            event_count: v.event_count,
            deposition_count: v.deposition_count,
            travel_count: v.travel_count,
            layer_count: v.layer_count,
            lifecycle_count: v.lifecycle_count,
            process_count: v.process_count,
            tool_epoch_count: v.tool_epoch_count,
            waste_count: v.waste_count,
            bounds_mm: required(v.bounds_mm, "replay bounds")?.try_into()?,
        };
        value.validate().map_err(|e| e.to_string())?;
        Ok(value)
    }
}
impl TryFrom<ReplayDisplayInfo> for rpc::ReplayDisplayInfo {
    type Error = String;
    fn try_from(v: ReplayDisplayInfo) -> Result<Self, String> {
        v.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            schema_version: v.schema_version,
            bundle_hash: v.bundle_hash.into(),
            verifier_version: v.verifier_version,
            frame: rpc::PrinterCoordinateFrame::try_from(v.frame)? as i32,
            event_count: v.event_count,
            deposition_count: v.deposition_count,
            travel_count: v.travel_count,
            layer_count: v.layer_count,
            lifecycle_count: v.lifecycle_count,
            process_count: v.process_count,
            tool_epoch_count: v.tool_epoch_count,
            waste_count: v.waste_count,
            bounds_mm: Some(v.bounds_mm.try_into()?),
        })
    }
}
impl TryFrom<rpc::ReplayDisplayDescriptor> for ReplayDisplayDescriptor {
    type Error = String;
    fn try_from(v: rpc::ReplayDisplayDescriptor) -> Result<Self, String> {
        let value = Self {
            info: required(v.info, "replay info")?.try_into()?,
            pages: if v.pages.len() > MAX_REPLAY_EVENTS.div_ceil(REPLAY_PAGE_EVENTS) as usize {
                return Err("replay page index exceeds representation".into());
            } else {
                v.pages
                    .into_iter()
                    .map(TryInto::try_into)
                    .collect::<Result<_, String>>()?
            },
            resource: super::artifact_to_view(
                required(v.resource, "replay resource")?,
                MAX_REPLAY_DISPLAY_BYTES as u64,
            )?,
        };
        value.validate().map_err(|e| e.to_string())?;
        Ok(value)
    }
}
impl TryFrom<ReplayDisplayDescriptor> for rpc::ReplayDisplayDescriptor {
    type Error = String;
    fn try_from(v: ReplayDisplayDescriptor) -> Result<Self, String> {
        v.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            info: Some(v.info.try_into()?),
            pages: v
                .pages
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, String>>()?,
            resource: Some(super::artifact_from_view(
                v.resource,
                MAX_REPLAY_DISPLAY_BYTES as u64,
            )?),
        })
    }
}

impl TryFrom<rpc::DeliveryPackageDescriptor> for DeliveryPackageDescriptor {
    type Error = String;
    fn try_from(v: rpc::DeliveryPackageDescriptor) -> Result<Self, String> {
        let info = required(v.info, "delivery package info")?;
        let format = match rpc::DeliveryPackageFormat::try_from(info.format)
            .map_err(|e| e.to_string())?
        {
            rpc::DeliveryPackageFormat::BambuGcode3mfV1 => DeliveryPackageFormat::BambuGcode3mfV1,
            rpc::DeliveryPackageFormat::Unspecified => {
                return Err("delivery package format must be explicit".into());
            }
        };
        if info.members.len() > 32 || info.checks.len() > 64 {
            return Err("delivery package lists exceed bound".into());
        }
        let value = Self {
            info: DeliveryPackageInfo {
                format,
                bundle_hash: SourceHash::parse(info.bundle_hash).map_err(|e| e.to_string())?,
                program_hash: SourceHash::parse(info.program_hash).map_err(|e| e.to_string())?,
                program_md5: info.program_md5,
                members: info.members,
                checks: info.checks,
            },
            resource: super::artifact_to_view(
                required(v.resource, "delivery package resource")?,
                MAX_DELIVERY_PACKAGE_BYTES,
            )?,
        };
        value.info.validate().map_err(|e| e.to_string())?;
        if value.resource.media_type != value.info.format.media_type() {
            return Err("delivery package media type mismatch".into());
        }
        Ok(value)
    }
}
impl TryFrom<DeliveryPackageDescriptor> for rpc::DeliveryPackageDescriptor {
    type Error = String;
    fn try_from(v: DeliveryPackageDescriptor) -> Result<Self, String> {
        v.info.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            info: Some(rpc::DeliveryPackageInfo {
                format: match v.info.format {
                    DeliveryPackageFormat::BambuGcode3mfV1 => {
                        rpc::DeliveryPackageFormat::BambuGcode3mfV1 as i32
                    }
                },
                bundle_hash: v.info.bundle_hash.as_str().into(),
                program_hash: v.info.program_hash.as_str().into(),
                program_md5: v.info.program_md5,
                members: v.info.members,
                checks: v.info.checks,
            }),
            resource: Some(super::artifact_from_view(
                v.resource,
                MAX_DELIVERY_PACKAGE_BYTES,
            )?),
        })
    }
}

impl TryFrom<rpc::ReplayPage> for ReplayPage {
    type Error = String;
    fn try_from(v: rpc::ReplayPage) -> Result<Self, String> {
        Ok(Self {
            first_event: v.first_event,
            event_count: v.event_count,
            hash: SourceHash::parse(v.hash).map_err(|e| e.to_string())?,
            first_line: v.first_line,
            last_line: v.last_line,
            first_layer: v.first_layer,
            last_layer: v.last_layer,
            bounds_mm: required(v.bounds_mm, "replay page bounds")?.try_into()?,
            physical_z_mm: [v.physical_lower_z_mm, v.physical_upper_z_mm],
        })
    }
}
impl TryFrom<ReplayPage> for rpc::ReplayPage {
    type Error = String;
    fn try_from(v: ReplayPage) -> Result<Self, String> {
        Ok(Self {
            first_event: v.first_event,
            event_count: v.event_count,
            hash: v.hash.into(),
            first_line: v.first_line,
            last_line: v.last_line,
            first_layer: v.first_layer,
            last_layer: v.last_layer,
            bounds_mm: Some(v.bounds_mm.try_into()?),
            physical_lower_z_mm: v.physical_z_mm[0],
            physical_upper_z_mm: v.physical_z_mm[1],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::{AabbMm, KernelIdentity};

    #[test]
    fn delivery_package_descriptor_and_job_delivery_round_trip_checked() {
        let hash = SourceHash::from_bytes(b"package");
        let descriptor = DeliveryPackageDescriptor {
            info: DeliveryPackageInfo {
                format: DeliveryPackageFormat::BambuGcode3mfV1,
                bundle_hash: SourceHash::from_bytes(b"bundle"),
                program_hash: SourceHash::from_bytes(b"program"),
                program_md5: "D41D8CD98F00B204E9800998ECF8427E".into(),
                members: vec![BAMBU_PLATE_GCODE.into()],
                checks: vec!["member set".into()],
            },
            resource: crate::ArtifactView {
                name: format!("artifacts/{}", hash.as_str()),
                size_bytes: "10".into(),
                sha256: hash.as_str().into(),
                media_type: BAMBU_PACKAGE_MEDIA_TYPE.into(),
            },
        };
        let wire = rpc::DeliveryPackageDescriptor::try_from(descriptor.clone()).unwrap();
        assert_eq!(
            DeliveryPackageDescriptor::try_from(wire.clone()).unwrap(),
            descriptor
        );
        for change in 0..4 {
            let mut bad = wire.clone();
            let info = bad.info.as_mut().unwrap();
            match change {
                0 => info.program_md5 = "d41d8cd98f00b204e9800998ecf8427e".into(),
                1 => info.members.clear(),
                2 => info.format = 0,
                _ => bad.resource.as_mut().unwrap().media_type = REPLAY_MEDIA_TYPE.into(),
            }
            assert!(
                DeliveryPackageDescriptor::try_from(bad).is_err(),
                "{change}"
            );
        }
        for output in [
            VerificationOutput::ReportOnly,
            VerificationOutput::ReportAndMotion,
            VerificationOutput::ReportAndDeliveryPackage,
            VerificationOutput::ReportMotionAndDeliveryPackage,
        ] {
            let wire = rpc::VerificationOutput::try_from(output).unwrap();
            assert_eq!(VerificationOutput::try_from(wire).unwrap(), output);
        }
        let package = DeliveryPackage::BambuGcode3mf {
            printer_model_id: "N2S".into(),
            printer_model: "Bambu Lab A1".into(),
            plate: BambuPlate::TexturedPeiPlate,
            series: BambuSeries::A1,
            ams: None,
        };
        let wire = super::super::manufacturing::delivery_to_rpc(package.clone());
        assert_eq!(
            super::super::manufacturing::delivery_from_rpc(wire.clone()).unwrap(),
            package
        );
        let mut bad = wire;
        let Some(rpc::delivery_package::Package::BambuGcode3mf(p)) = bad.package.as_mut() else {
            unreachable!()
        };
        p.plate = 0;
        assert!(super::super::manufacturing::delivery_from_rpc(bad).is_err());

        // Single-nozzle Bambu AMS delivery and verification wire round-trip.
        let ams_package = DeliveryPackage::BambuGcode3mf {
            printer_model_id: "N2S".into(),
            printer_model: "Bambu Lab A1".into(),
            plate: BambuPlate::TexturedPeiPlate,
            series: BambuSeries::A1,
            ams: Some(BambuAms {
                slots: vec![
                    AmsSlot {
                        polymer_family: "PLA".into(),
                        display_srgb: Some([0x1F, 0x4E, 0x79]),
                        filament_diameter_mm: 1.75,
                        nozzle_temperature_c: 220.0,
                        first_layer_nozzle_temperature_c: 220.0,
                        flush_temperature_c: 220.0,
                        flush_volumetric_speed_mm3_s: 12.0,
                        cost_per_kg_usd: None,
                    },
                    AmsSlot {
                        polymer_family: "PETG".into(),
                        display_srgb: Some([0xFF, 0x66, 0x00]),
                        filament_diameter_mm: 1.75,
                        nozzle_temperature_c: 245.0,
                        first_layer_nozzle_temperature_c: 245.0,
                        flush_temperature_c: 245.0,
                        flush_volumetric_speed_mm3_s: 10.0,
                        cost_per_kg_usd: None,
                    },
                ],
                support_slot: None,
                support_interface_slot: Some(1),
                occurrence_slots: Vec::new(),
                flush_volumes_mm3: vec![0.0, 500.0, 500.0, 0.0],
                prime_tower: Some(AmsPrimeTower {
                    origin_xy_mm: [10.0, 200.0],
                    size_xy_mm: [35.0, 35.0],
                    bead_width_mm: 0.44,
                    prime_volume_mm3: 20.0,
                    print_speed_mm_s: 100.0,
                }),
                flush_into_infill: false,
                flush_into_support: false,
            }),
        };
        let wire_ams = super::super::manufacturing::delivery_to_rpc(ams_package.clone());
        assert_eq!(
            super::super::manufacturing::delivery_from_rpc(wire_ams.clone()).unwrap(),
            ams_package
        );
        let mut bad_ams = wire_ams;
        let Some(rpc::delivery_package::Package::BambuGcode3mf(p)) = bad_ams.package.as_mut()
        else {
            unreachable!()
        };
        p.ams.as_mut().unwrap().flush_volumes_mm3[0] = 25.0;
        assert!(super::super::manufacturing::delivery_from_rpc(bad_ams).is_err());

        let ams_ver = AmsVerification {
            slots: vec![
                AmsSlotAccounting {
                    slot: 0,
                    model_filament_length_mm: 500.0,
                    support_filament_length_mm: 20.0,
                    adhesion_filament_length_mm: 15.0,
                    priming_filament_length_mm: 25.0,
                    flush_filament_length_mm: 208.0,
                    tower_filament_length_mm: 60.0,
                    used_for_object: true,
                    used_for_support: true,
                },
                AmsSlotAccounting {
                    slot: 1,
                    model_filament_length_mm: 0.0,
                    support_filament_length_mm: 30.0,
                    adhesion_filament_length_mm: 0.0,
                    priming_filament_length_mm: 0.0,
                    flush_filament_length_mm: 208.0,
                    tower_filament_length_mm: 12.0,
                    used_for_object: false,
                    used_for_support: true,
                },
            ],
            change_count: 2,
            sequence: vec![0, 1, 0],
            tower_deposition_segments: 16,
            tower_travel_segments: 4,
            tower_layers: 3,
            total_flush_filament_length_mm: 416.0,
            total_tower_filament_length_mm: 72.0,
        };
        let wire_ver = super::super::manufacturing::ams_verification_to_rpc(ams_ver.clone());
        assert_eq!(
            super::super::manufacturing::ams_verification_from_rpc(wire_ver.clone()).unwrap(),
            ams_ver
        );
        let mut bad_ver = wire_ver;
        bad_ver.sequence = vec![0, 0, 1];
        assert!(super::super::manufacturing::ams_verification_from_rpc(bad_ver).is_err());
    }

    fn display() -> ReplayDisplayDescriptor {
        let hash = SourceHash::from_bytes(b"replay");
        let mut descriptor = ReplayDisplayDescriptor {
            pages: vec![],
            info: ReplayDisplayInfo {
                schema_version: REPLAY_SCHEMA_VERSION,
                bundle_hash: SourceHash::from_bytes(b"bundle"),
                verifier_version: "1".into(),
                frame: PrinterCoordinateFrame::RightHandedMillimetres,
                event_count: 4,
                deposition_count: 2,
                travel_count: 2,
                layer_count: 1,
                lifecycle_count: 0,
                process_count: 0,
                tool_epoch_count: 0,
                waste_count: 0,
                bounds_mm: AabbMm::new([0.0; 3], [1.0; 3]).unwrap(),
            },
            resource: crate::ArtifactView {
                name: format!("artifacts/{}", hash.as_str()),
                sha256: hash.as_str().into(),
                size_bytes: (REPLAY_HEADER_BYTES + 4 * REPLAY_RECORD_BYTES).to_string(),
                media_type: REPLAY_MEDIA_TYPE.into(),
            },
        };
        descriptor.pages = vec![ReplayPage {
            first_event: 0,
            event_count: 4,
            hash: SourceHash::from_bytes(b"page"),
            first_line: 1,
            last_line: 4,
            first_layer: 0,
            last_layer: 0,
            bounds_mm: descriptor.info.bounds_mm,
            physical_z_mm: [0., 1.],
        }];
        descriptor
    }
    #[test]
    fn replay_wire_rejects_unspecified_output_frames_sizes_hashes_and_counts() {
        assert!(VerificationOutput::try_from(rpc::VerificationOutput::Unspecified).is_err());
        let command = crate::manufacturing::ManufacturingCommand::Inspect {
            layout_id: crate::project::PrintLayoutId::new(),
            session_id: crate::geometry::SessionId::new(),
            base_revision: ProjectRevision(7),
            output: VerificationOutput::ReportAndMotion,
        };
        let wire = rpc::VerifyManufacturingRequest::try_from(command.clone()).unwrap();
        assert_eq!(
            crate::manufacturing::ManufacturingCommand::try_from(wire.clone()).unwrap(),
            command
        );
        for output in [0, i32::MAX] {
            let mut invalid = wire.clone();
            invalid.output = output;
            assert!(crate::manufacturing::ManufacturingCommand::try_from(invalid).is_err());
        }
        let descriptor = display();
        let wire = rpc::ReplayDisplayDescriptor::try_from(descriptor.clone()).unwrap();
        assert_eq!(
            ReplayDisplayDescriptor::try_from(wire.clone()).unwrap(),
            descriptor
        );
        let mut invalid = wire.clone();
        invalid.info.as_mut().unwrap().frame = 0;
        assert!(ReplayDisplayDescriptor::try_from(invalid).is_err());
        let mut invalid = wire.clone();
        invalid.info.as_mut().unwrap().bundle_hash = "BAD".into();
        assert!(ReplayDisplayDescriptor::try_from(invalid).is_err());
        let mut invalid = wire.clone();
        invalid.info.as_mut().unwrap().event_count = 200_001;
        assert!(ReplayDisplayDescriptor::try_from(invalid).is_err());
        let mut invalid = wire.clone();
        invalid.resource.as_mut().unwrap().size_bytes += 1;
        assert!(ReplayDisplayDescriptor::try_from(invalid).is_err());
        let mut invalid = wire;
        invalid.resource.as_mut().unwrap().media_type = "application/json".into();
        assert!(ReplayDisplayDescriptor::try_from(invalid).is_err());
        let mut limit = descriptor.info.clone();
        limit.event_count = 200_000;
        limit.deposition_count = 100_000;
        limit.travel_count = 100_000;
        assert!(limit.byte_count().is_ok());
        limit.travel_count += 1;
        assert!(limit.validate().is_err());
    }

    #[test]
    fn inspection_provenance_is_checked_and_bound_to_record() {
        let descriptor = display();
        let record = ManufacturingArtifactRecord {
            hash: descriptor.info.bundle_hash.clone(),
            input_hash: SourceHash::from_bytes(b"input"),
            byte_count: 10,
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
                native_geometry: NativeGeometryCoverageSummary {
                    requested_shape_error_mm: 0.1,
                    achieved_shape_error_mm: 0.0,
                    height_merge_mm: 0.0025,
                    height_analysis_count: 1,
                    slab_count: 1,
                    certified_layer_count: 1,
                    event_count: 2,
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
                paths: 2,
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
            },
        };
        descriptor.validate_for_record(&record).unwrap();
        let provenance = ManufacturingInspectionProvenance {
            project_id: ProjectId::new(),
            workflow: JobWorkflow::DiagnosticBodyOnly,
            surface_color: Vec::new(),
            input_revision: ProjectRevision(9),
            input_hash: record.input_hash.clone(),
            surface_overlays: crate::surface::SurfaceOverlays::empty(),
            process_document: crate::process::ProcessDocument::empty(),
            kernel: KernelIdentity {
                name: "monstertruck".into(),
                version: "0.4.1".into(),
                revision: "rev".into(),
            },
            planner_version: "1".into(),
            emitter_version: "1".into(),
            verifier_version: "1".into(),
        };
        let wire = rpc::ManufacturingInspectionProvenance::try_from(provenance.clone()).unwrap();
        assert_eq!(
            ManufacturingInspectionProvenance::try_from(wire.clone()).unwrap(),
            provenance
        );
        let mut missing = wire.clone();
        missing.workflow = None;
        assert!(ManufacturingInspectionProvenance::try_from(missing).is_err());
        let mut invalid = wire;
        invalid.verifier_version = "x".repeat(MAX_MANUFACTURING_LABEL_BYTES + 1);
        assert!(ManufacturingInspectionProvenance::try_from(invalid).is_err());
        let result = crate::geometry::JobResult::ManufacturingVerified {
            record: record.clone(),
            provenance: provenance.clone(),
            replay_display: Some(descriptor.clone()),
            delivery_package: None,
            report: VerificationReport {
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
                coverage: vec!["actual replay".into()],
                limitations: vec!["software only".into()],
                deposition_segments: 2,
                travel_segments: 2,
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
            },
            resource: crate::ArtifactView {
                name: format!("artifacts/{}", record.hash.as_str()),
                sha256: record.hash.as_str().into(),
                size_bytes: "10".into(),
                media_type: "application/x-spiling-manufacturing-bundle".into(),
            },
        };
        let result_wire = rpc::NativeOperationResult::try_from(result.clone()).unwrap();
        assert_eq!(
            crate::geometry::JobResult::try_from(result_wire.clone()).unwrap(),
            result
        );
        let rpc::native_operation_result::Result::ManufacturingVerified(mut verified) =
            result_wire.result.unwrap()
        else {
            panic!("wrong native result")
        };
        verified
            .replay_display
            .as_mut()
            .unwrap()
            .info
            .as_mut()
            .unwrap()
            .verifier_version = "other".into();
        assert!(
            crate::geometry::JobResult::try_from(rpc::NativeOperationResult {
                result: Some(rpc::native_operation_result::Result::ManufacturingVerified(
                    verified.clone()
                ))
            })
            .is_err()
        );
        verified.replay_display = None;
        verified.provenance = None;
        assert!(
            crate::geometry::JobResult::try_from(rpc::NativeOperationResult {
                result: Some(rpc::native_operation_result::Result::ManufacturingVerified(
                    verified
                ))
            })
            .is_err()
        );
        let mut wrong_record = record;
        wrong_record.input_hash = SourceHash::from_bytes(b"other");
        assert!(provenance.validate_for_record(&wrong_record).is_err());
    }
}

#[cfg(test)]
mod routed_display_wire_tests {
    use super::*;
    use crate::geometry::AabbMm;

    #[test]
    fn tool_epochs_and_waste_survive_wire_and_remain_counted() {
        let info = ReplayDisplayInfo {
            schema_version: REPLAY_SCHEMA_VERSION,
            bundle_hash: SourceHash::from_bytes(b"bundle"),
            verifier_version: "wire-test".into(),
            frame: PrinterCoordinateFrame::RightHandedMillimetres,
            event_count: 12,
            deposition_count: 4,
            travel_count: 2,
            layer_count: 1,
            lifecycle_count: 2,
            process_count: 2,
            tool_epoch_count: 2,
            waste_count: 2,
            bounds_mm: AabbMm::new([0.0; 3], [10.0; 3]).unwrap(),
        };
        let wire = rpc::ReplayDisplayInfo::try_from(info.clone()).unwrap();
        assert_eq!(ReplayDisplayInfo::try_from(wire.clone()).unwrap(), info);
        let mut invalid = wire.clone();
        invalid.tool_epoch_count = 0;
        assert!(ReplayDisplayInfo::try_from(invalid).is_err());
        let mut invalid = wire.clone();
        invalid.waste_count = 5;
        assert!(ReplayDisplayInfo::try_from(invalid).is_err());
        let mut invalid = wire;
        invalid.event_count -= 1;
        assert!(ReplayDisplayInfo::try_from(invalid).is_err());
    }
}
