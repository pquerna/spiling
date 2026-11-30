// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

//! Protobuf wire adapters for direct LAN printer delivery (`Manufacturing.SendToPrinter`).

use super::{required, session_parent};
use crate::{geometry::*, manufacturing::*, project::*, rpc};

/// Validated LAN delivery request target (with transient credentials kept out of receipts).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrinterDeliveryTarget {
    Moonraker {
        target: MoonrakerTarget,
        api_key: Option<String>,
    },
    BambuLan {
        target: BambuLanTarget,
        access_code: String,
    },
    PrusaLink {
        target: PrusaLinkTarget,
        api_key: String,
    },
    OctoPrint {
        target: OctoPrintTarget,
        api_key: String,
    },
}

fn validate_api_key(label: &str, key: &str) -> Result<(), String> {
    if key.trim().is_empty() || key.len() > 256 || key.chars().any(char::is_control) {
        return Err(format!(
            "{label} API key must be 1..=256 non-control characters"
        ));
    }
    Ok(())
}

fn validate_moonraker_api_key(api_key: &Option<String>) -> Result<(), String> {
    if let Some(key) = api_key {
        validate_api_key("Moonraker", key)?;
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendToPrinterCommand {
    pub session_id: SessionId,
    pub layout_id: PrintLayoutId,
    pub base_revision: ProjectRevision,
    pub filename: String,
    pub timeout_seconds: u32,
    pub target: PrinterDeliveryTarget,
}

impl TryFrom<rpc::SendToPrinterRequest> for SendToPrinterCommand {
    type Error = String;
    fn try_from(value: rpc::SendToPrinterRequest) -> Result<Self, String> {
        let session_id = session_parent(&value.parent)?;
        let layout_id = PrintLayoutId::parse(value.layout_id).map_err(|e| e.to_string())?;
        let target = match required(value.target, "delivery target")? {
            rpc::send_to_printer_request::Target::Moonraker(m) => {
                let port = u16::try_from(m.port).map_err(|_| "Moonraker port out of u16 range")?;
                let api_key = m.api_key.filter(|k| !k.is_empty());
                validate_moonraker_api_key(&api_key)?;
                let target = MoonrakerTarget {
                    host: m.host,
                    port,
                    start_print: m.start_print,
                    use_tls: m.use_tls,
                };
                target.validate().map_err(|e| e.to_string())?;
                PrinterDeliveryTarget::Moonraker { target, api_key }
            }
            rpc::send_to_printer_request::Target::BambuLan(b) => {
                let ftps_port =
                    u16::try_from(b.ftps_port).map_err(|_| "Bambu FTPS port out of u16 range")?;
                let mqtt_port =
                    u16::try_from(b.mqtt_port).map_err(|_| "Bambu MQTT port out of u16 range")?;
                if b.access_code.trim().is_empty() || b.access_code.len() > 64 {
                    return Err("Bambu LAN access code must be 1..=64 characters".into());
                }
                let target = BambuLanTarget {
                    host: b.host,
                    serial: b.serial,
                    ftps_port,
                    mqtt_port,
                    start_print: b.start_print,
                    bed_leveling: b.bed_leveling,
                    flow_cali: b.flow_cali,
                    vibration_cali: b.vibration_cali,
                    timelapse: b.timelapse,
                    tls_cert_sha256: b.tls_cert_sha256,
                };
                target.validate().map_err(|e| e.to_string())?;
                PrinterDeliveryTarget::BambuLan {
                    target,
                    access_code: b.access_code,
                }
            }
            rpc::send_to_printer_request::Target::PrusaLink(p) => {
                let port = u16::try_from(p.port).map_err(|_| "PrusaLink port out of u16 range")?;
                validate_api_key("PrusaLink", &p.api_key)?;
                let target = PrusaLinkTarget {
                    host: p.host,
                    port,
                    storage: if p.storage.is_empty() {
                        "usb".into()
                    } else {
                        p.storage
                    },
                    start_print: p.start_print,
                    use_tls: p.use_tls,
                };
                target.validate().map_err(|e| e.to_string())?;
                PrinterDeliveryTarget::PrusaLink {
                    target,
                    api_key: p.api_key,
                }
            }
            rpc::send_to_printer_request::Target::OctoPrint(o) => {
                let port = u16::try_from(o.port).map_err(|_| "OctoPrint port out of u16 range")?;
                validate_api_key("OctoPrint", &o.api_key)?;
                let target = OctoPrintTarget {
                    host: o.host,
                    port,
                    start_print: o.start_print,
                    use_tls: o.use_tls,
                };
                target.validate().map_err(|e| e.to_string())?;
                PrinterDeliveryTarget::OctoPrint {
                    target,
                    api_key: o.api_key,
                }
            }
        };
        if value.filename.trim().is_empty() || value.filename.len() > 128 {
            return Err("delivery filename must be 1..=128 characters".into());
        }
        let timeout_seconds = if value.timeout_seconds == 0 {
            30
        } else {
            value.timeout_seconds.clamp(1, 120)
        };
        Ok(Self {
            session_id,
            layout_id,
            base_revision: ProjectRevision(value.base_revision),
            filename: value.filename,
            timeout_seconds,
            target,
        })
    }
}

impl TryFrom<SendToPrinterCommand> for rpc::SendToPrinterRequest {
    type Error = String;
    fn try_from(value: SendToPrinterCommand) -> Result<Self, String> {
        let target = match value.target {
            PrinterDeliveryTarget::Moonraker { target: m, api_key } => {
                m.validate().map_err(|e| e.to_string())?;
                let api_key = api_key.filter(|k| !k.is_empty());
                validate_moonraker_api_key(&api_key)?;
                rpc::send_to_printer_request::Target::Moonraker(rpc::MoonrakerDeliveryTarget {
                    host: m.host,
                    port: u32::from(m.port),
                    start_print: m.start_print,
                    use_tls: m.use_tls,
                    api_key,
                })
            }
            PrinterDeliveryTarget::BambuLan {
                target: b,
                access_code,
            } => {
                b.validate().map_err(|e| e.to_string())?;
                if access_code.trim().is_empty() || access_code.len() > 64 {
                    return Err("Bambu LAN access code must be 1..=64 characters".into());
                }
                rpc::send_to_printer_request::Target::BambuLan(rpc::BambuLanDeliveryTarget {
                    host: b.host,
                    serial: b.serial,
                    ftps_port: u32::from(b.ftps_port),
                    mqtt_port: u32::from(b.mqtt_port),
                    start_print: b.start_print,
                    bed_leveling: b.bed_leveling,
                    flow_cali: b.flow_cali,
                    vibration_cali: b.vibration_cali,
                    timelapse: b.timelapse,
                    access_code,
                    tls_cert_sha256: b.tls_cert_sha256,
                })
            }
            PrinterDeliveryTarget::PrusaLink { target: p, api_key } => {
                p.validate().map_err(|e| e.to_string())?;
                validate_api_key("PrusaLink", &api_key)?;
                rpc::send_to_printer_request::Target::PrusaLink(rpc::PrusaLinkDeliveryTarget {
                    host: p.host,
                    port: u32::from(p.port),
                    storage: p.storage,
                    start_print: p.start_print,
                    use_tls: p.use_tls,
                    api_key,
                })
            }
            PrinterDeliveryTarget::OctoPrint { target: o, api_key } => {
                o.validate().map_err(|e| e.to_string())?;
                validate_api_key("OctoPrint", &api_key)?;
                rpc::send_to_printer_request::Target::OctoPrint(rpc::OctoPrintDeliveryTarget {
                    host: o.host,
                    port: u32::from(o.port),
                    start_print: o.start_print,
                    use_tls: o.use_tls,
                    api_key,
                })
            }
        };
        Ok(Self {
            parent: format!("sessions/{}", value.session_id.as_str()),
            layout_id: value.layout_id.as_str().to_owned(),
            base_revision: value.base_revision.0,
            filename: value.filename,
            timeout_seconds: value.timeout_seconds,
            target: Some(target),
        })
    }
}

impl TryFrom<rpc::SubmissionReceipt> for SubmissionReceipt {
    type Error = String;
    fn try_from(value: rpc::SubmissionReceipt) -> Result<Self, String> {
        let protocol = match rpc::LanDeliveryProtocol::try_from(value.protocol)
            .map_err(|_| "unknown LAN delivery protocol")?
        {
            rpc::LanDeliveryProtocol::Unspecified => {
                return Err("LAN delivery protocol is unspecified".into());
            }
            rpc::LanDeliveryProtocol::BambuLanFtpsMqtt => LanDeliveryProtocol::BambuLanFtpsMqtt,
            rpc::LanDeliveryProtocol::KlipperMoonrakerHttp => {
                LanDeliveryProtocol::KlipperMoonrakerHttp
            }
            rpc::LanDeliveryProtocol::PrusaLinkHttp => LanDeliveryProtocol::PrusaLinkHttp,
            rpc::LanDeliveryProtocol::OctoPrintHttp => LanDeliveryProtocol::OctoPrintHttp,
        };
        let outcome = match rpc::SubmissionOutcome::try_from(value.outcome)
            .map_err(|_| "unknown submission outcome")?
        {
            rpc::SubmissionOutcome::Unspecified => {
                return Err("submission outcome is unspecified".into());
            }
            rpc::SubmissionOutcome::Confirmed => SubmissionOutcome::Confirmed,
            rpc::SubmissionOutcome::Refused => SubmissionOutcome::Refused,
            rpc::SubmissionOutcome::Uncertain => SubmissionOutcome::Uncertain,
        };
        let receipt = Self {
            protocol,
            outcome,
            endpoint: value.endpoint,
            filename: value.filename,
            artifact_sha256: SourceHash::parse(value.artifact_sha256).map_err(|e| e.to_string())?,
            artifact_md5: value.artifact_md5,
            payload_bytes: value.payload_bytes,
            submitted_at_unix_s: value.submitted_at_unix_s,
            print_started: value.print_started,
            replay_on_restart: value.replay_on_restart,
            transport_status: value.transport_status,
        };
        receipt.validate().map_err(|e| e.to_string())?;
        Ok(receipt)
    }
}

impl TryFrom<SubmissionReceipt> for rpc::SubmissionReceipt {
    type Error = String;
    fn try_from(value: SubmissionReceipt) -> Result<Self, String> {
        value.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            protocol: match value.protocol {
                LanDeliveryProtocol::BambuLanFtpsMqtt => {
                    rpc::LanDeliveryProtocol::BambuLanFtpsMqtt as i32
                }
                LanDeliveryProtocol::KlipperMoonrakerHttp => {
                    rpc::LanDeliveryProtocol::KlipperMoonrakerHttp as i32
                }
                LanDeliveryProtocol::PrusaLinkHttp => {
                    rpc::LanDeliveryProtocol::PrusaLinkHttp as i32
                }
                LanDeliveryProtocol::OctoPrintHttp => {
                    rpc::LanDeliveryProtocol::OctoPrintHttp as i32
                }
            },
            outcome: match value.outcome {
                SubmissionOutcome::Confirmed => rpc::SubmissionOutcome::Confirmed as i32,
                SubmissionOutcome::Refused => rpc::SubmissionOutcome::Refused as i32,
                SubmissionOutcome::Uncertain => rpc::SubmissionOutcome::Uncertain as i32,
            },
            endpoint: value.endpoint,
            filename: value.filename,
            artifact_sha256: value.artifact_sha256.into(),
            artifact_md5: value.artifact_md5,
            payload_bytes: value.payload_bytes,
            submitted_at_unix_s: value.submitted_at_unix_s,
            print_started: value.print_started,
            replay_on_restart: value.replay_on_restart,
            transport_status: value.transport_status,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lan_delivery_command_and_receipt_roundtrip_and_refuse_public_hosts() {
        let cmd = SendToPrinterCommand {
            session_id: SessionId::new(),
            layout_id: PrintLayoutId::new(),
            base_revision: ProjectRevision(3),
            filename: "part.gcode".into(),
            timeout_seconds: 15,
            target: PrinterDeliveryTarget::Moonraker {
                target: MoonrakerTarget {
                    host: "127.0.0.1".into(),
                    port: 7125,
                    start_print: true,
                    use_tls: false,
                },
                api_key: Some("test-api-key-123".into()),
            },
        };
        let wire = rpc::SendToPrinterRequest::try_from(cmd.clone()).unwrap();
        assert_eq!(SendToPrinterCommand::try_from(wire).unwrap(), cmd);

        let receipt = SubmissionReceipt {
            protocol: LanDeliveryProtocol::KlipperMoonrakerHttp,
            outcome: SubmissionOutcome::Confirmed,
            endpoint: "http://127.0.0.1:7125/server/files/upload".into(),
            filename: "part.gcode".into(),
            artifact_sha256: SourceHash::from_bytes(b"G28\n"),
            artifact_md5: "0123456789ABCDEF0123456789ABCDEF".into(),
            payload_bytes: 4,
            submitted_at_unix_s: 1_700_000_000,
            print_started: true,
            replay_on_restart: false,
            transport_status: "HTTP 201 Created".into(),
        };
        let wire_r = rpc::SubmissionReceipt::try_from(receipt.clone()).unwrap();
        assert_eq!(SubmissionReceipt::try_from(wire_r).unwrap(), receipt);
    }
}
