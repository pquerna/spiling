// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0

//! Explicit, opt-in direct LAN printer delivery adapters (Bambu Lab LAN FTPS +
//! MQTT `print.project_file` and Klipper / Moonraker HTTP upload).
//!
//! Delivery is strictly opt-in and never replayed automatically across engine
//! restarts. Every staged transfer requires an independently verified artifact
//! (`VerificationReport::verified == true`) and produces a durable
//! [`SubmissionReceipt`] recording the target, content digests, and outcome.

use super::md5;
use crate::error;
use serde::{Deserialize, Serialize};
use spiling_contracts::geometry::SourceHash;
use spiling_contracts::manufacturing::*;
use std::net::IpAddr;

/// Supported direct LAN printer delivery protocols.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LanDeliveryProtocol {
    BambuLanFtpsMqtt,
    KlipperMoonrakerHttp,
}

/// Explicit Bambu Lab LAN-mode printer endpoint (FTPS port 990 + MQTTS port 8883).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BambuLanTarget {
    /// Printer LAN IP address (RFC 1918 / loopback) or `.local` mDNS hostname.
    pub host: String,
    /// Printer serial number (used in MQTT topic `device/<serial>/request`).
    pub serial: String,
    /// Explicit FTPS port (default 990).
    pub ftps_port: u16,
    /// Explicit MQTTS port (default 8883).
    pub mqtt_port: u16,
    /// Start printing immediately after upload; false uploads only.
    pub start_print: bool,
    pub bed_leveling: bool,
    pub flow_cali: bool,
    pub vibration_cali: bool,
    pub timelapse: bool,
}

impl BambuLanTarget {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        validate_lan_host(&self.host)?;
        let serial = self.serial.trim();
        if serial.is_empty()
            || serial != self.serial
            || serial.len() > 32
            || !serial
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(error(
                ManufacturingErrorCode::InvalidSpecification,
                "Bambu LAN target requires an alphanumeric printer serial number",
            ));
        }
        if self.ftps_port == 0 || self.mqtt_port == 0 {
            return Err(error(
                ManufacturingErrorCode::InvalidSpecification,
                "Bambu LAN ports must be non-zero",
            ));
        }
        Ok(())
    }
}

/// Prepared Bambu Lab LAN transfer plan (FTPS upload target + MQTT print command).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BambuLanSubmission {
    pub ftps_url: String,
    pub ftps_username: &'static str,
    pub mqtt_broker: String,
    pub mqtt_topic: String,
    pub mqtt_payload_json: String,
    pub filename: String,
    pub payload_md5: String,
    pub payload_sha256: SourceHash,
    pub payload_bytes: usize,
}

/// Explicit Klipper / Moonraker LAN HTTP upload endpoint.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MoonrakerTarget {
    /// Moonraker LAN IP address (RFC 1918 / loopback) or `.local` hostname.
    pub host: String,
    /// Moonraker HTTP port (typically 7125 or 80).
    pub port: u16,
    /// Start printing immediately after upload (`print=true`).
    pub start_print: bool,
}

impl MoonrakerTarget {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        validate_lan_host(&self.host)?;
        if self.port == 0 {
            return Err(error(
                ManufacturingErrorCode::InvalidSpecification,
                "Moonraker port must be non-zero",
            ));
        }
        Ok(())
    }
}

/// Prepared Klipper / Moonraker HTTP multipart upload request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoonrakerSubmission {
    pub upload_url: String,
    pub content_type: String,
    pub body: Vec<u8>,
    pub filename: String,
    pub payload_md5: String,
    pub payload_sha256: SourceHash,
    pub payload_bytes: usize,
}

/// Durable receipt recorded for an explicit user-triggered LAN print submission.
/// Never auto-replayed on restart.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SubmissionReceipt {
    pub protocol: LanDeliveryProtocol,
    pub endpoint: String,
    pub filename: String,
    pub artifact_sha256: SourceHash,
    pub artifact_md5: String,
    pub payload_bytes: u64,
    pub submitted_at_unix_s: u64,
    pub print_started: bool,
    pub replay_on_restart: bool,
    pub transport_status: String,
}

impl SubmissionReceipt {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        if self.replay_on_restart {
            return Err(error(
                ManufacturingErrorCode::InvalidSpecification,
                "printer submissions must never replay automatically on restart",
            ));
        }
        if self.endpoint.trim().is_empty()
            || self.filename.trim().is_empty()
            || self.artifact_md5.len() != 32
            || !self.artifact_md5.bytes().all(|b| b.is_ascii_hexdigit())
            || self.payload_bytes == 0
        {
            return Err(error(
                ManufacturingErrorCode::InvalidSpecification,
                "incomplete or malformed printer submission receipt",
            ));
        }
        Ok(())
    }
}

fn validate_lan_host(host: &str) -> Result<(), ManufacturingError> {
    let trimmed = host.trim();
    if trimmed.is_empty() || trimmed != host || trimmed.len() > 253 {
        return Err(error(
            ManufacturingErrorCode::InvalidSpecification,
            "LAN printer host must be a non-empty trimmed IP or .local hostname",
        ));
    }
    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        let allowed = match ip {
            IpAddr::V4(v4) => v4.is_private() || v4.is_loopback() || v4.is_link_local(),
            IpAddr::V6(v6) => {
                v6.is_loopback()
                    || (v6.segments()[0] & 0xfe00) == 0xfc00
                    || (v6.segments()[0] & 0xffc0) == 0xfe80
            }
        };
        if !allowed {
            return Err(error(
                ManufacturingErrorCode::InvalidSpecification,
                "direct LAN delivery accepts only private RFC1918/ULA, link-local, or loopback addresses",
            ));
        }
        return Ok(());
    }
    if trimmed.eq_ignore_ascii_case("localhost")
        || (trimmed.ends_with(".local")
            && trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.'))
    {
        return Ok(());
    }
    Err(error(
        ManufacturingErrorCode::InvalidSpecification,
        "direct LAN delivery host must be a private LAN IP, localhost, or .local mDNS hostname",
    ))
}

fn sanitize_filename(raw: &str, required_ext: &str) -> Result<String, ManufacturingError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
        || trimmed.chars().any(char::is_control)
        || !trimmed.ends_with(required_ext)
        || trimmed.len() > 128
    {
        return Err(error(
            ManufacturingErrorCode::InvalidSpecification,
            format!("delivery filename must be a clean basename ending in {required_ext}"),
        ));
    }
    Ok(trimmed.to_string())
}

fn md5_hex(bytes: &[u8]) -> String {
    let mut hasher = md5::Md5::default();
    hasher.update(bytes);
    md5::upper_hex(&hasher.finish())
}

/// Build an explicit Bambu Lab LAN FTPS + MQTT `print.project_file` submission
/// from an independently verified `.gcode.3mf` package and verification report.
pub fn prepare_bambu_lan_submission(
    target: &BambuLanTarget,
    intent: &ManufacturingIntent,
    verification: &VerificationReport,
    filename: &str,
    package_bytes: &[u8],
) -> Result<BambuLanSubmission, ManufacturingError> {
    target.validate()?;
    if !verification.verified {
        return Err(error(
            ManufacturingErrorCode::VerificationFailed,
            "cannot deliver an unverified manufacturing artifact to a printer",
        ));
    }
    let filename = sanitize_filename(filename, ".gcode.3mf")?;
    if package_bytes.is_empty() {
        return Err(error(
            ManufacturingErrorCode::InvalidSpecification,
            "cannot deliver an empty .gcode.3mf package",
        ));
    }
    let ams = match &intent.printer.workflow {
        JobWorkflow::CompleteMarlin { job } => job.bambu_ams(),
        _ => None,
    };
    let use_ams = ams.is_some();
    let ams_mapping: Vec<u8> = match ams {
        Some(a) => (0..a.slots.len() as u8).collect(),
        None => vec![0],
    };
    let payload_md5 = md5_hex(package_bytes);
    let payload_sha256 = SourceHash::from_bytes(package_bytes);
    let mqtt_payload = serde_json::json!({
        "print": {
            "sequence_id": "1",
            "command": "project_file",
            "param": "Metadata/plate_1.gcode",
            "project_id": "0",
            "profile_id": "0",
            "task_id": "0",
            "subtask_id": "0",
            "subtask_name": filename,
            "file": filename,
            "url": format!("ftp://{filename}"),
            "md5": payload_md5,
            "timelapse": target.timelapse,
            "bed_type": "auto",
            "bed_leveling": target.bed_leveling,
            "flow_cali": target.flow_cali,
            "vibration_cali": target.vibration_cali,
            "layer_inspect": false,
            "use_ams": use_ams,
            "ams_mapping": ams_mapping,
        }
    });
    Ok(BambuLanSubmission {
        ftps_url: format!("ftps://{}:{}/{filename}", target.host, target.ftps_port),
        ftps_username: "bblp",
        mqtt_broker: format!("mqtts://{}:{}", target.host, target.mqtt_port),
        mqtt_topic: format!("device/{}/request", target.serial),
        mqtt_payload_json: mqtt_payload.to_string(),
        filename,
        payload_md5,
        payload_sha256,
        payload_bytes: package_bytes.len(),
    })
}

/// Build an explicit Klipper / Moonraker HTTP `multipart/form-data` upload
/// request from an independently verified G-code program and verification report.
pub fn prepare_moonraker_submission(
    target: &MoonrakerTarget,
    verification: &VerificationReport,
    filename: &str,
    gcode_bytes: &[u8],
) -> Result<MoonrakerSubmission, ManufacturingError> {
    target.validate()?;
    if !verification.verified {
        return Err(error(
            ManufacturingErrorCode::VerificationFailed,
            "cannot deliver an unverified manufacturing program to Moonraker",
        ));
    }
    let filename = sanitize_filename(filename, ".gcode")?;
    if gcode_bytes.is_empty() {
        return Err(error(
            ManufacturingErrorCode::InvalidSpecification,
            "cannot deliver an empty G-code program",
        ));
    }
    let payload_md5 = md5_hex(gcode_bytes);
    let payload_sha256 = SourceHash::from_bytes(gcode_bytes);
    let boundary = format!("----SpilingBoundary{}", &payload_md5[..16]);
    let mut body = Vec::with_capacity(gcode_bytes.len() + 512);
    let push = |buf: &mut Vec<u8>, text: &str| buf.extend_from_slice(text.as_bytes());
    push(&mut body, &format!("--{boundary}\r\n"));
    push(
        &mut body,
        "Content-Disposition: form-data; name=\"root\"\r\n\r\ngcodes\r\n",
    );
    push(&mut body, &format!("--{boundary}\r\n"));
    push(
        &mut body,
        &format!(
            "Content-Disposition: form-data; name=\"print\"\r\n\r\n{}\r\n",
            if target.start_print { "true" } else { "false" }
        ),
    );
    push(&mut body, &format!("--{boundary}\r\n"));
    push(
        &mut body,
        &format!(
            "Content-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: text/plain\r\n\r\n"
        ),
    );
    body.extend_from_slice(gcode_bytes);
    push(&mut body, &format!("\r\n--{boundary}--\r\n"));
    Ok(MoonrakerSubmission {
        upload_url: format!("http://{}:{}/server/files/upload", target.host, target.port),
        content_type: format!("multipart/form-data; boundary={boundary}"),
        body,
        filename,
        payload_md5,
        payload_sha256,
        payload_bytes: gcode_bytes.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verified_report() -> VerificationReport {
        VerificationReport {
            job_time: None,
            layer_height: LayerHeightAssessment {
                policy: LayerHeightPolicy::Preferred,
                requested_mm: 0.2,
                selected_mm: 0.2,
                reason: LayerHeightReason::Requested,
                realized_min_mm: 0.2,
                realized_max_mm: 0.2,
                layer_count: 1,
                differing_layer_count: 0,
                first_differing_layer: None,
            },
            verified: true,
            coverage: Vec::new(),
            limitations: Vec::new(),
            deposition_segments: 8,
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
            routing: None,
            flow_limited_segments: 0,
            cooling_slowed_layers: 0,
            minimum_cooling_scale: 1.0,
            estimated_seconds: None,
            ams: None,
        }
    }

    #[test]
    fn bambu_lan_and_moonraker_delivery_stage_verified_artifacts_and_refuse_invalid_targets() {
        let catalog = spiling_contracts::hardware::builtin_catalog().unwrap();
        let setup = catalog.find_setup("bambulab.x1c.04").unwrap();
        let hw = std::sync::Arc::new(catalog.stock_capture(setup).unwrap());
        let pla = crate::generic_selection(setup, "PLA").unwrap();
        let intent = crate::create_default_intent(
            hw,
            pla,
            crate::QualityPreset::Standard,
            crate::SupportChoice::Off,
        )
        .unwrap();
        let report = verified_report();

        // 1. Bambu LAN submission with RFC1918 IP succeeds and produces valid MQTT JSON.
        let bambu_target = BambuLanTarget {
            host: "192.168.1.42".into(),
            serial: "01P00A123456789".into(),
            ftps_port: 990,
            mqtt_port: 8883,
            start_print: true,
            bed_leveling: true,
            flow_cali: true,
            vibration_cali: false,
            timelapse: false,
        };
        let sub = prepare_bambu_lan_submission(
            &bambu_target,
            &intent,
            &report,
            "bracket.gcode.3mf",
            b"PK\x03\x04fake-verified-3mf",
        )
        .unwrap();
        assert_eq!(sub.ftps_url, "ftps://192.168.1.42:990/bracket.gcode.3mf");
        assert_eq!(sub.mqtt_topic, "device/01P00A123456789/request");
        let parsed: serde_json::Value = serde_json::from_str(&sub.mqtt_payload_json).unwrap();
        assert_eq!(parsed["print"]["command"], "project_file");
        assert_eq!(parsed["print"]["md5"], sub.payload_md5);

        // 2. Public internet IP and unverified report are strictly refused.
        let mut public_target = bambu_target.clone();
        public_target.host = "8.8.8.8".into();
        assert!(
            prepare_bambu_lan_submission(
                &public_target,
                &intent,
                &report,
                "bracket.gcode.3mf",
                b"PK\x03\x04"
            )
            .is_err()
        );
        let mut unverified = report.clone();
        unverified.verified = false;
        assert!(
            prepare_bambu_lan_submission(
                &bambu_target,
                &intent,
                &unverified,
                "bracket.gcode.3mf",
                b"PK\x03\x04"
            )
            .is_err()
        );

        // 3. Klipper / Moonraker multipart upload staging.
        let moon = MoonrakerTarget {
            host: "voron.local".into(),
            port: 7125,
            start_print: true,
        };
        let msub =
            prepare_moonraker_submission(&moon, &report, "bracket.gcode", b"G28\nG1 X10 E1\n")
                .unwrap();
        assert_eq!(
            msub.upload_url,
            "http://voron.local:7125/server/files/upload"
        );
        let body_str = String::from_utf8(msub.body.clone()).unwrap();
        assert!(body_str.contains("name=\"root\"\r\n\r\ngcodes"));
        assert!(body_str.contains("name=\"print\"\r\n\r\ntrue"));
        assert!(body_str.contains("filename=\"bracket.gcode\""));

        // 4. Durable SubmissionReceipt refuses replay_on_restart = true.
        let mut receipt = SubmissionReceipt {
            protocol: LanDeliveryProtocol::BambuLanFtpsMqtt,
            endpoint: sub.ftps_url.clone(),
            filename: sub.filename.clone(),
            artifact_sha256: sub.payload_sha256.clone(),
            artifact_md5: sub.payload_md5.clone(),
            payload_bytes: sub.payload_bytes as u64,
            submitted_at_unix_s: 1_700_000_000,
            print_started: true,
            replay_on_restart: false,
            transport_status: "uploaded".into(),
        };
        receipt.validate().unwrap();
        receipt.replay_on_restart = true;
        assert!(receipt.validate().is_err());
    }
}
