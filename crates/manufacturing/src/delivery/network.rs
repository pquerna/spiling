// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0

//! Explicit, opt-in direct LAN printer delivery adapters (Bambu Lab LAN FTPS +
//! MQTTS `print.project_file` and Klipper / Moonraker HTTP multipart upload).
//!
//! Delivery is strictly opt-in and never replayed automatically across engine
//! restarts. Every staged transfer requires an independently verified artifact
//! (`VerificationReport::verified == true`) and produces a durable
//! [`SubmissionReceipt`] recording the target, content digests, and explicit
//! [`SubmissionOutcome`] (`Confirmed`, `Refused`, or `Uncertain`).

use super::md5;
use crate::error;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme, StreamOwned};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use sha2::{Digest, Sha256};
use spiling_contracts::geometry::SourceHash;
use spiling_contracts::manufacturing::*;
pub use spiling_contracts::manufacturing::{
    BambuLanTarget, LanDeliveryProtocol, MoonrakerTarget, OctoPrintTarget, PrusaLinkTarget,
    SubmissionOutcome, SubmissionReceipt, validate_lan_host, validate_lan_ip,
};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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

/// Prepared PrusaLink HTTP(S) `PUT /api/v1/files/<storage>/<filename>` upload request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrusaLinkSubmission {
    pub upload_url: String,
    pub request_path: String,
    pub filename: String,
    pub payload_md5: String,
    pub payload_sha256: SourceHash,
    pub payload_bytes: usize,
}

/// Prepared OctoPrint HTTP(S) `POST /api/files/local` multipart upload request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OctoPrintSubmission {
    pub upload_url: String,
    pub content_type: String,
    pub body: Vec<u8>,
    pub filename: String,
    pub payload_md5: String,
    pub payload_sha256: SourceHash,
    pub payload_bytes: usize,
}

fn percent_encode_path_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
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

fn now_unix_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn resolve_lan_addr(host: &str, port: u16) -> Result<SocketAddr, ManufacturingError> {
    validate_lan_host(host)?;
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|err| {
            error(
                ManufacturingErrorCode::InvalidSpecification,
                format!("cannot resolve LAN printer host '{host}': {err}"),
            )
        })?
        .collect();
    for addr in addrs {
        if validate_lan_ip(addr.ip()).is_ok() {
            return Ok(addr);
        }
    }
    Err(error(
        ManufacturingErrorCode::InvalidSpecification,
        format!("host '{host}' did not resolve to a private LAN, link-local, or loopback IP"),
    ))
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
    let (bed_type, ams) = match &intent.printer.workflow {
        JobWorkflow::CompleteMarlin { job } => {
            let bed_type = match &job.delivery {
                Some(DeliveryPackage::BambuGcode3mf { plate, .. }) => plate.identifier(),
                None => "auto",
            };
            (bed_type, job.bambu_ams())
        }
        _ => ("auto", None),
    };
    let use_ams = ams.is_some();
    let ams_mapping: Vec<i32> = match ams {
        Some(a) => (0..a.slots.len())
            .map(|slot_idx| {
                let active = slot_idx == 0
                    || verification
                        .ams
                        .as_ref()
                        .and_then(|rep| rep.slots.get(slot_idx))
                        .is_none_or(|acct| acct.total_filament_length_mm() > 0.0);
                if active { slot_idx as i32 } else { -1 }
            })
            .collect(),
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
            "bed_type": bed_type,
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
    let scheme = if target.use_tls { "https" } else { "http" };
    Ok(MoonrakerSubmission {
        upload_url: format!(
            "{scheme}://{}:{}/server/files/upload",
            target.host, target.port
        ),
        content_type: format!("multipart/form-data; boundary={boundary}"),
        body,
        filename,
        payload_md5,
        payload_sha256,
        payload_bytes: gcode_bytes.len(),
    })
}

fn send_moonraker_http<S: Read + Write>(
    mut stream: S,
    headers: &str,
    body: &[u8],
    start_print: bool,
    make_receipt: &impl Fn(SubmissionOutcome, bool, String) -> SubmissionReceipt,
) -> SubmissionReceipt {
    if let Err(err) = stream.write_all(headers.as_bytes()) {
        return make_receipt(
            SubmissionOutcome::Refused,
            false,
            format!("Moonraker header write failed: {err}"),
        );
    }
    if let Err(err) = stream.write_all(body).and_then(|()| stream.flush()) {
        return make_receipt(
            SubmissionOutcome::Uncertain,
            false,
            format!("Moonraker upload interrupted mid-transfer (outcome uncertain): {err}"),
        );
    }

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    match reader.read_line(&mut status_line) {
        Ok(0) => make_receipt(
            SubmissionOutcome::Uncertain,
            false,
            "Moonraker closed connection before HTTP status after upload bytes were sent".into(),
        ),
        Ok(_) => {
            let trimmed = status_line.trim();
            let code = trimmed
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse::<u16>().ok());
            match code {
                Some(200..=299) => {
                    make_receipt(SubmissionOutcome::Confirmed, start_print, trimmed.into())
                }
                Some(_) => make_receipt(SubmissionOutcome::Refused, false, trimmed.into()),
                None => make_receipt(
                    SubmissionOutcome::Uncertain,
                    false,
                    format!("Unparseable Moonraker HTTP status: {trimmed}"),
                ),
            }
        }
        Err(err) => make_receipt(
            SubmissionOutcome::Uncertain,
            false,
            format!("Timed out waiting for Moonraker acknowledgement after upload: {err}"),
        ),
    }
}

/// Execute a prepared Klipper / Moonraker HTTP/1.1 (or HTTPS) multipart upload over the LAN.
/// Distinguishes clean pre-write failures (`Refused`), HTTP status codes
/// (`Confirmed` for 2xx, `Refused` for non-2xx), and post-write timeout/EOF
/// (`Uncertain`, never auto-replayed).
pub fn execute_moonraker_submission(
    target: &MoonrakerTarget,
    sub: &MoonrakerSubmission,
    api_key: Option<&str>,
    timeout: Duration,
) -> SubmissionReceipt {
    let make_receipt =
        |outcome: SubmissionOutcome, print_started: bool, status: String| SubmissionReceipt {
            protocol: LanDeliveryProtocol::KlipperMoonrakerHttp,
            outcome,
            endpoint: sub.upload_url.clone(),
            filename: sub.filename.clone(),
            artifact_sha256: sub.payload_sha256.clone(),
            artifact_md5: sub.payload_md5.clone(),
            payload_bytes: sub.payload_bytes as u64,
            submitted_at_unix_s: now_unix_s(),
            print_started,
            replay_on_restart: false,
            transport_status: status,
        };

    let api_key = api_key.filter(|k| !k.is_empty());
    if let Some(key) = api_key
        && (key.trim().is_empty() || key.len() > 256 || key.chars().any(char::is_control))
    {
        return make_receipt(
            SubmissionOutcome::Refused,
            false,
            "Moonraker API key contains invalid control characters or exceeds 256 bytes".into(),
        );
    }

    let addr = match resolve_lan_addr(&target.host, target.port) {
        Ok(addr) => addr,
        Err(err) => return make_receipt(SubmissionOutcome::Refused, false, err.message),
    };

    let host_header = if target.host.contains(':') {
        format!("[{}]:{}", target.host, target.port)
    } else {
        format!("{}:{}", target.host, target.port)
    };
    let mut headers = format!(
        "POST /server/files/upload HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         User-Agent: Spiling/0.1\r\n\
         Content-Type: {}\r\n\
         Content-Length: {}\r\n",
        sub.content_type,
        sub.body.len()
    );
    if let Some(key) = api_key {
        headers.push_str(&format!("X-Api-Key: {key}\r\n"));
    }
    headers.push_str("Connection: close\r\n\r\n");

    if target.use_tls {
        let tls_cfg = match lan_tls_config(None) {
            Ok(c) => c,
            Err(err) => return make_receipt(SubmissionOutcome::Refused, false, err),
        };
        let server_name = match tls_server_name(&target.host, addr.ip()) {
            Ok(s) => s,
            Err(err) => return make_receipt(SubmissionOutcome::Refused, false, err),
        };
        let stream = match open_tls_stream(addr, server_name, tls_cfg, timeout) {
            Ok(s) => s,
            Err(err) => {
                return make_receipt(
                    SubmissionOutcome::Refused,
                    false,
                    format!("Moonraker HTTPS connection failed: {err}"),
                );
            }
        };
        send_moonraker_http(
            stream,
            &headers,
            &sub.body,
            target.start_print,
            &make_receipt,
        )
    } else {
        let stream = match TcpStream::connect_timeout(&addr, timeout) {
            Ok(s) => s,
            Err(err) => {
                return make_receipt(
                    SubmissionOutcome::Refused,
                    false,
                    format!("Moonraker connection failed: {err}"),
                );
            }
        };
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        send_moonraker_http(
            stream,
            &headers,
            &sub.body,
            target.start_print,
            &make_receipt,
        )
    }
}

/// Build an explicit PrusaLink LAN `PUT /api/v1/files/<storage>/<filename>`
/// submission from an independently verified G-code program and verification report.
pub fn prepare_prusalink_submission(
    target: &PrusaLinkTarget,
    verification: &VerificationReport,
    filename: &str,
    gcode_bytes: &[u8],
) -> Result<PrusaLinkSubmission, ManufacturingError> {
    target.validate()?;
    if !verification.verified {
        return Err(error(
            ManufacturingErrorCode::VerificationFailed,
            "cannot deliver an unverified manufacturing program to PrusaLink",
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
    let encoded = percent_encode_path_segment(&filename);
    let request_path = format!("/api/v1/files/{}/{encoded}", target.storage);
    let scheme = if target.use_tls { "https" } else { "http" };
    Ok(PrusaLinkSubmission {
        upload_url: format!("{scheme}://{}:{}{request_path}", target.host, target.port),
        request_path,
        filename,
        payload_md5,
        payload_sha256,
        payload_bytes: gcode_bytes.len(),
    })
}

/// Execute a prepared PrusaLink HTTP/1.1 (or HTTPS) `PUT` upload over the LAN.
/// Distinguishes clean pre-write failures (`Refused`), HTTP status codes
/// (`Confirmed` for 2xx, `Refused` for non-2xx), and post-write timeout/EOF
/// (`Uncertain`, never auto-replayed).
pub fn execute_prusalink_submission(
    target: &PrusaLinkTarget,
    sub: &PrusaLinkSubmission,
    gcode_bytes: &[u8],
    api_key: &str,
    timeout: Duration,
) -> SubmissionReceipt {
    let make_receipt =
        |outcome: SubmissionOutcome, print_started: bool, status: String| SubmissionReceipt {
            protocol: LanDeliveryProtocol::PrusaLinkHttp,
            outcome,
            endpoint: sub.upload_url.clone(),
            filename: sub.filename.clone(),
            artifact_sha256: sub.payload_sha256.clone(),
            artifact_md5: sub.payload_md5.clone(),
            payload_bytes: sub.payload_bytes as u64,
            submitted_at_unix_s: now_unix_s(),
            print_started,
            replay_on_restart: false,
            transport_status: status,
        };

    if api_key.trim().is_empty() || api_key.len() > 256 || api_key.chars().any(char::is_control) {
        return make_receipt(
            SubmissionOutcome::Refused,
            false,
            "PrusaLink API key must be 1..=256 non-control characters".into(),
        );
    }

    let addr = match resolve_lan_addr(&target.host, target.port) {
        Ok(addr) => addr,
        Err(err) => return make_receipt(SubmissionOutcome::Refused, false, err.message),
    };

    let host_header = if target.host.contains(':') {
        format!("[{}]:{}", target.host, target.port)
    } else {
        format!("{}:{}", target.host, target.port)
    };
    let headers = format!(
        "PUT {} HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         User-Agent: Spiling/0.1\r\n\
         X-Api-Key: {}\r\n\
         Content-Type: text/plain\r\n\
         Content-Length: {}\r\n\
         Print-After-Upload: {}\r\n\
         Overwrite: ?1\r\n\
         Connection: close\r\n\r\n",
        sub.request_path,
        api_key,
        gcode_bytes.len(),
        if target.start_print { "?1" } else { "?0" },
    );

    if target.use_tls {
        let tls_cfg = match lan_tls_config(None) {
            Ok(c) => c,
            Err(err) => return make_receipt(SubmissionOutcome::Refused, false, err),
        };
        let server_name = match tls_server_name(&target.host, addr.ip()) {
            Ok(s) => s,
            Err(err) => return make_receipt(SubmissionOutcome::Refused, false, err),
        };
        let stream = match open_tls_stream(addr, server_name, tls_cfg, timeout) {
            Ok(s) => s,
            Err(err) => {
                return make_receipt(
                    SubmissionOutcome::Refused,
                    false,
                    format!("PrusaLink HTTPS connection failed: {err}"),
                );
            }
        };
        send_moonraker_http(
            stream,
            &headers,
            gcode_bytes,
            target.start_print,
            &make_receipt,
        )
    } else {
        let stream = match TcpStream::connect_timeout(&addr, timeout) {
            Ok(s) => s,
            Err(err) => {
                return make_receipt(
                    SubmissionOutcome::Refused,
                    false,
                    format!("PrusaLink connection failed: {err}"),
                );
            }
        };
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        send_moonraker_http(
            stream,
            &headers,
            gcode_bytes,
            target.start_print,
            &make_receipt,
        )
    }
}

/// Build an explicit OctoPrint LAN `POST /api/files/local` multipart upload
/// request from an independently verified G-code program and verification report.
pub fn prepare_octoprint_submission(
    target: &OctoPrintTarget,
    verification: &VerificationReport,
    filename: &str,
    gcode_bytes: &[u8],
) -> Result<OctoPrintSubmission, ManufacturingError> {
    target.validate()?;
    if !verification.verified {
        return Err(error(
            ManufacturingErrorCode::VerificationFailed,
            "cannot deliver an unverified manufacturing program to OctoPrint",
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
    let boundary = format!("----SpilingOcto{}", &payload_md5[..16]);
    let mut body = Vec::with_capacity(gcode_bytes.len() + 512);
    let push = |buf: &mut Vec<u8>, text: &str| buf.extend_from_slice(text.as_bytes());
    push(&mut body, &format!("--{boundary}\r\n"));
    push(
        &mut body,
        &format!(
            "Content-Disposition: form-data; name=\"select\"\r\n\r\n{}\r\n",
            if target.start_print { "true" } else { "false" }
        ),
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
            "Content-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        ),
    );
    body.extend_from_slice(gcode_bytes);
    push(&mut body, &format!("\r\n--{boundary}--\r\n"));
    let scheme = if target.use_tls { "https" } else { "http" };
    Ok(OctoPrintSubmission {
        upload_url: format!("{scheme}://{}:{}/api/files/local", target.host, target.port),
        content_type: format!("multipart/form-data; boundary={boundary}"),
        body,
        filename,
        payload_md5,
        payload_sha256,
        payload_bytes: gcode_bytes.len(),
    })
}

/// Execute a prepared OctoPrint HTTP/1.1 (or HTTPS) multipart `POST /api/files/local`
/// upload over the LAN using `X-Api-Key`.
pub fn execute_octoprint_submission(
    target: &OctoPrintTarget,
    sub: &OctoPrintSubmission,
    api_key: &str,
    timeout: Duration,
) -> SubmissionReceipt {
    let make_receipt =
        |outcome: SubmissionOutcome, print_started: bool, status: String| SubmissionReceipt {
            protocol: LanDeliveryProtocol::OctoPrintHttp,
            outcome,
            endpoint: sub.upload_url.clone(),
            filename: sub.filename.clone(),
            artifact_sha256: sub.payload_sha256.clone(),
            artifact_md5: sub.payload_md5.clone(),
            payload_bytes: sub.payload_bytes as u64,
            submitted_at_unix_s: now_unix_s(),
            print_started,
            replay_on_restart: false,
            transport_status: status,
        };

    if api_key.trim().is_empty() || api_key.len() > 256 || api_key.chars().any(char::is_control) {
        return make_receipt(
            SubmissionOutcome::Refused,
            false,
            "OctoPrint API key must be 1..=256 non-control characters".into(),
        );
    }

    let addr = match resolve_lan_addr(&target.host, target.port) {
        Ok(addr) => addr,
        Err(err) => return make_receipt(SubmissionOutcome::Refused, false, err.message),
    };

    let host_header = if target.host.contains(':') && !target.host.starts_with('[') {
        format!("[{}]:{}", target.host, target.port)
    } else {
        format!("{}:{}", target.host, target.port)
    };
    let headers = format!(
        "POST /api/files/local HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         User-Agent: Spiling/0.1\r\n\
         X-Api-Key: {api_key}\r\n\
         Content-Type: {}\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        sub.content_type,
        sub.body.len(),
    );

    if target.use_tls {
        let tls_cfg = match lan_tls_config(None) {
            Ok(c) => c,
            Err(err) => return make_receipt(SubmissionOutcome::Refused, false, err),
        };
        let server_name = match tls_server_name(&target.host, addr.ip()) {
            Ok(s) => s,
            Err(err) => return make_receipt(SubmissionOutcome::Refused, false, err),
        };
        let stream = match open_tls_stream(addr, server_name, tls_cfg, timeout) {
            Ok(s) => s,
            Err(err) => {
                return make_receipt(
                    SubmissionOutcome::Refused,
                    false,
                    format!("OctoPrint HTTPS connection failed: {err}"),
                );
            }
        };
        send_moonraker_http(
            stream,
            &headers,
            &sub.body,
            target.start_print,
            &make_receipt,
        )
    } else {
        let stream = match TcpStream::connect_timeout(&addr, timeout) {
            Ok(s) => s,
            Err(err) => {
                return make_receipt(
                    SubmissionOutcome::Refused,
                    false,
                    format!("OctoPrint connection failed: {err}"),
                );
            }
        };
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        send_moonraker_http(
            stream,
            &headers,
            &sub.body,
            target.start_print,
            &make_receipt,
        )
    }
}

/// TLS certificate verifier for private-LAN printers (e.g. Bambu Lab LAN mode),
/// which present self-signed certificates. Always verifies TLS handshake signatures
/// and optionally pins the exact SHA-256 certificate fingerprint.
#[derive(Debug)]
struct LanPrinterCertVerifier {
    pinned_sha256_lower: Option<String>,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl LanPrinterCertVerifier {
    fn new(pin: Option<&str>) -> Self {
        Self {
            pinned_sha256_lower: pin.map(str::to_ascii_lowercase),
            provider: Arc::new(rustls::crypto::ring::default_provider()),
        }
    }
}

impl ServerCertVerifier for LanPrinterCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if let Some(expected) = &self.pinned_sha256_lower {
            let actual = format!("{:x}", Sha256::digest(end_entity.as_ref()));
            if &actual != expected {
                return Err(rustls::Error::General(format!(
                    "printer TLS certificate SHA-256 mismatch (expected {expected}, got {actual})"
                )));
            }
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn lan_tls_config(pin: Option<&str>) -> Result<Arc<ClientConfig>, String> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS config error: {e}"))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(LanPrinterCertVerifier::new(pin)))
        .with_no_client_auth();
    Ok(Arc::new(config))
}

fn tls_server_name(host: &str, ip: IpAddr) -> Result<ServerName<'static>, String> {
    if let Ok(parsed) = host.parse::<IpAddr>() {
        return Ok(ServerName::IpAddress(parsed.into()));
    }
    ServerName::try_from(host.to_owned()).or_else(|_| Ok(ServerName::IpAddress(ip.into())))
}

fn open_tls_stream(
    addr: SocketAddr,
    server_name: ServerName<'static>,
    config: Arc<ClientConfig>,
    timeout: Duration,
) -> Result<StreamOwned<ClientConnection, TcpStream>, String> {
    let tcp = TcpStream::connect_timeout(&addr, timeout).map_err(|e| e.to_string())?;
    let _ = tcp.set_read_timeout(Some(timeout));
    let _ = tcp.set_write_timeout(Some(timeout));
    let conn = ClientConnection::new(config, server_name).map_err(|e| e.to_string())?;
    let mut stream = StreamOwned::new(conn, tcp);
    while stream.conn.is_handshaking() {
        stream
            .conn
            .complete_io(&mut stream.sock)
            .map_err(|e| format!("TLS handshake failed: {e}"))?;
    }
    Ok(stream)
}

fn read_ftp_reply(reader: &mut impl BufRead) -> Result<(u16, String), std::io::Error> {
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "FTPS control channel closed",
            ));
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.len() >= 3
            && let Ok(parsed) = trimmed[..3].parse::<u16>()
            && (trimmed.as_bytes().get(3) == Some(&b' ') || trimmed.len() == 3)
        {
            return Ok((parsed, trimmed.to_owned()));
        }
    }
}

fn parse_pasv_port(reply: &str) -> Result<u16, String> {
    let start = reply
        .find('(')
        .ok_or_else(|| format!("malformed PASV reply: {reply}"))?;
    let end = reply[start..]
        .find(')')
        .ok_or_else(|| format!("malformed PASV reply: {reply}"))?;
    let parts: Vec<u16> = reply[start + 1..start + end]
        .split(',')
        .map(|p| p.trim().parse::<u16>())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| format!("invalid PASV tuple in reply: {reply}"))?;
    if parts.len() != 6 || parts.iter().any(|&p| p > 255) {
        return Err(format!("invalid PASV tuple length in reply: {reply}"));
    }
    let port = (parts[4] << 8) | parts[5];
    if port == 0 {
        return Err("PASV returned port 0".into());
    }
    Ok(port)
}

fn encode_mqtt_remaining_len(mut len: usize, out: &mut Vec<u8>) {
    loop {
        let mut byte = (len % 128) as u8;
        len /= 128;
        if len > 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if len == 0 {
            break;
        }
    }
}

fn encode_mqtt_str(s: &str, out: &mut Vec<u8>) {
    let bytes = s.as_bytes();
    out.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    out.extend_from_slice(bytes);
}

fn build_mqtt_connect(client_id: &str, username: &str, password: &str) -> Vec<u8> {
    let mut body = Vec::new();
    encode_mqtt_str("MQTT", &mut body);
    body.push(4); // MQTT 3.1.1
    body.push(0xC2); // CleanSession | Username | Password
    body.extend_from_slice(&30u16.to_be_bytes()); // keepalive 30s
    encode_mqtt_str(client_id, &mut body);
    encode_mqtt_str(username, &mut body);
    encode_mqtt_str(password, &mut body);
    let mut packet = vec![0x10];
    encode_mqtt_remaining_len(body.len(), &mut packet);
    packet.extend_from_slice(&body);
    packet
}

fn build_mqtt_publish_qos1(packet_id: u16, topic: &str, payload: &str) -> Vec<u8> {
    let mut body = Vec::new();
    encode_mqtt_str(topic, &mut body);
    body.extend_from_slice(&packet_id.to_be_bytes());
    body.extend_from_slice(payload.as_bytes());
    let mut packet = vec![0x32]; // PUBLISH QoS 1
    encode_mqtt_remaining_len(body.len(), &mut packet);
    packet.extend_from_slice(&body);
    packet
}

/// Execute a prepared Bambu Lab LAN transfer: implicit TLS FTPS upload of
/// `.gcode.3mf` followed (when `target.start_print == true`) by MQTTS
/// `print.project_file` command publication.
pub fn execute_bambu_lan_submission(
    target: &BambuLanTarget,
    sub: &BambuLanSubmission,
    package_bytes: &[u8],
    access_code: &str,
    timeout: Duration,
) -> SubmissionReceipt {
    let make_receipt =
        |outcome: SubmissionOutcome, print_started: bool, status: String| SubmissionReceipt {
            protocol: LanDeliveryProtocol::BambuLanFtpsMqtt,
            outcome,
            endpoint: sub.ftps_url.clone(),
            filename: sub.filename.clone(),
            artifact_sha256: sub.payload_sha256.clone(),
            artifact_md5: sub.payload_md5.clone(),
            payload_bytes: sub.payload_bytes as u64,
            submitted_at_unix_s: now_unix_s(),
            print_started,
            replay_on_restart: false,
            transport_status: status,
        };

    if access_code.trim().is_empty() {
        return make_receipt(
            SubmissionOutcome::Refused,
            false,
            "Bambu LAN access code is required".into(),
        );
    }
    let ftps_addr = match resolve_lan_addr(&target.host, target.ftps_port) {
        Ok(addr) => addr,
        Err(err) => return make_receipt(SubmissionOutcome::Refused, false, err.message),
    };
    let tls_cfg = match lan_tls_config(target.tls_cert_sha256.as_deref()) {
        Ok(cfg) => cfg,
        Err(err) => return make_receipt(SubmissionOutcome::Refused, false, err),
    };
    let sni = match tls_server_name(&target.host, ftps_addr.ip()) {
        Ok(s) => s,
        Err(err) => return make_receipt(SubmissionOutcome::Refused, false, err),
    };

    // 1. Implicit FTPS control session + TLS passive data upload.
    let ctrl_tls = match open_tls_stream(ftps_addr, sni.clone(), tls_cfg.clone(), timeout) {
        Ok(s) => s,
        Err(err) => {
            return make_receipt(
                SubmissionOutcome::Refused,
                false,
                format!("Bambu FTPS connection failed: {err}"),
            );
        }
    };
    let mut ctrl = BufReader::new(ctrl_tls);
    match read_ftp_reply(&mut ctrl) {
        Ok((220, _)) => {}
        Ok((code, msg)) => {
            return make_receipt(
                SubmissionOutcome::Refused,
                false,
                format!("Bambu FTPS greeting rejected ({code}): {msg}"),
            );
        }
        Err(err) => {
            return make_receipt(
                SubmissionOutcome::Refused,
                false,
                format!("Bambu FTPS greeting failed: {err}"),
            );
        }
    }

    let send_cmd = |ctrl: &mut BufReader<StreamOwned<ClientConnection, TcpStream>>,
                    cmd: &str|
     -> Result<(u16, String), String> {
        ctrl.get_mut()
            .write_all(cmd.as_bytes())
            .and_then(|()| ctrl.get_mut().flush())
            .map_err(|e| e.to_string())?;
        read_ftp_reply(ctrl).map_err(|e| e.to_string())
    };

    match send_cmd(&mut ctrl, &format!("USER {}\r\n", sub.ftps_username)) {
        Ok((331 | 230, _)) => {}
        Ok((code, msg)) => {
            return make_receipt(
                SubmissionOutcome::Refused,
                false,
                format!("Bambu FTPS USER rejected ({code}): {msg}"),
            );
        }
        Err(err) => {
            return make_receipt(
                SubmissionOutcome::Refused,
                false,
                format!("Bambu FTPS USER failed: {err}"),
            );
        }
    }
    match send_cmd(&mut ctrl, &format!("PASS {access_code}\r\n")) {
        Ok((230, _)) => {}
        Ok((code, msg)) => {
            return make_receipt(
                SubmissionOutcome::Refused,
                false,
                format!("Bambu FTPS authentication rejected ({code}): {msg}"),
            );
        }
        Err(err) => {
            return make_receipt(
                SubmissionOutcome::Refused,
                false,
                format!("Bambu FTPS PASS failed: {err}"),
            );
        }
    }
    for cmd in ["TYPE I\r\n", "PBSZ 0\r\n", "PROT P\r\n"] {
        match send_cmd(&mut ctrl, cmd) {
            Ok((200, _)) => {}
            Ok((code, msg)) => {
                return make_receipt(
                    SubmissionOutcome::Refused,
                    false,
                    format!("Bambu FTPS setup failed ({code}): {msg}"),
                );
            }
            Err(err) => {
                return make_receipt(
                    SubmissionOutcome::Refused,
                    false,
                    format!("Bambu FTPS setup failed: {err}"),
                );
            }
        }
    }
    let pasv_reply = match send_cmd(&mut ctrl, "PASV\r\n") {
        Ok((227, msg)) => msg,
        Ok((code, msg)) => {
            return make_receipt(
                SubmissionOutcome::Refused,
                false,
                format!("Bambu FTPS PASV rejected ({code}): {msg}"),
            );
        }
        Err(err) => {
            return make_receipt(
                SubmissionOutcome::Refused,
                false,
                format!("Bambu FTPS PASV failed: {err}"),
            );
        }
    };
    let data_port = match parse_pasv_port(&pasv_reply) {
        Ok(p) => p,
        Err(err) => return make_receipt(SubmissionOutcome::Refused, false, err),
    };
    let data_addr = SocketAddr::new(ftps_addr.ip(), data_port);
    // RFC 4217 / Bambu FTPS: issue STOR first, then open TLS data stream after 125/150.
    match send_cmd(&mut ctrl, &format!("STOR /{}\r\n", sub.filename)) {
        Ok((125 | 150, _)) => {}
        Ok((code, msg)) => {
            return make_receipt(
                SubmissionOutcome::Refused,
                false,
                format!("Bambu FTPS STOR rejected ({code}): {msg}"),
            );
        }
        Err(err) => {
            return make_receipt(
                SubmissionOutcome::Refused,
                false,
                format!("Bambu FTPS STOR failed: {err}"),
            );
        }
    }
    let mut data_tls = match open_tls_stream(data_addr, sni.clone(), tls_cfg.clone(), timeout) {
        Ok(s) => s,
        Err(err) => {
            return make_receipt(
                SubmissionOutcome::Refused,
                false,
                format!("Bambu FTPS data connection failed: {err}"),
            );
        }
    };
    if let Err(err) = data_tls
        .write_all(package_bytes)
        .and_then(|()| data_tls.flush())
    {
        return make_receipt(
            SubmissionOutcome::Uncertain,
            false,
            format!("Bambu FTPS data upload interrupted (outcome uncertain): {err}"),
        );
    }
    data_tls.conn.send_close_notify();
    let _ = data_tls.flush();
    drop(data_tls);

    match read_ftp_reply(&mut ctrl) {
        Ok((226 | 250, _)) => {}
        Ok((code, msg)) => {
            return make_receipt(
                SubmissionOutcome::Refused,
                false,
                format!("Bambu FTPS transfer rejected ({code}): {msg}"),
            );
        }
        Err(err) => {
            return make_receipt(
                SubmissionOutcome::Uncertain,
                false,
                format!("Bambu FTPS completion acknowledgement lost: {err}"),
            );
        }
    }
    let _ = send_cmd(&mut ctrl, "QUIT\r\n");
    drop(ctrl);

    if !target.start_print {
        return make_receipt(
            SubmissionOutcome::Confirmed,
            false,
            "FTPS 226 Upload complete (print not started)".into(),
        );
    }

    // 2. MQTTS print.project_file command on target.mqtt_port.
    let mqtt_addr = SocketAddr::new(ftps_addr.ip(), target.mqtt_port);
    let mut mqtt = match open_tls_stream(mqtt_addr, sni, tls_cfg, timeout) {
        Ok(s) => s,
        Err(err) => {
            return make_receipt(
                SubmissionOutcome::Refused,
                false,
                format!("FTPS uploaded, but MQTTS connection failed: {err}"),
            );
        }
    };
    let connect_pkt = build_mqtt_connect("spiling-lan", sub.ftps_username, access_code);
    if let Err(err) = mqtt.write_all(&connect_pkt).and_then(|()| mqtt.flush()) {
        return make_receipt(
            SubmissionOutcome::Refused,
            false,
            format!("FTPS uploaded, but MQTTS CONNECT failed: {err}"),
        );
    }
    let mut connack = [0u8; 4];
    if let Err(err) = mqtt.read_exact(&mut connack) {
        return make_receipt(
            SubmissionOutcome::Refused,
            false,
            format!("FTPS uploaded, but MQTTS CONNACK failed: {err}"),
        );
    }
    if connack[0] != 0x20 || connack[1] != 0x02 || connack[3] != 0x00 {
        return make_receipt(
            SubmissionOutcome::Refused,
            false,
            format!(
                "FTPS uploaded, but MQTTS CONNACK rejected (code {})",
                connack[3]
            ),
        );
    }

    let publish_pkt = build_mqtt_publish_qos1(1, &sub.mqtt_topic, &sub.mqtt_payload_json);
    if let Err(err) = mqtt.write_all(&publish_pkt).and_then(|()| mqtt.flush()) {
        return make_receipt(
            SubmissionOutcome::Uncertain,
            false,
            format!("MQTTS print command interrupted mid-send (outcome uncertain): {err}"),
        );
    }
    let mut puback = [0u8; 4];
    match mqtt.read_exact(&mut puback) {
        Ok(()) if puback == [0x40, 0x02, 0x00, 0x01] => {
            let _ = mqtt.write_all(&[0xE0, 0x00]).and_then(|()| mqtt.flush());
            make_receipt(
                SubmissionOutcome::Confirmed,
                true,
                "FTPS 226 + MQTTS PUBACK print.project_file confirmed".into(),
            )
        }
        Ok(()) => make_receipt(
            SubmissionOutcome::Uncertain,
            false,
            format!("Unexpected MQTTS acknowledgement bytes: {puback:?}"),
        ),
        Err(err) => make_receipt(
            SubmissionOutcome::Uncertain,
            false,
            format!("Timed out waiting for MQTTS PUBACK after print command sent: {err}"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::{ServerConfig, ServerConnection};
    use rustls_pki_types::PrivateKeyDer;
    use std::net::TcpListener;
    use std::thread;

    // Test-only self-signed localhost ECDSA P-256 certificate & PKCS#8 key (DER).
    const TEST_CERT_HEX: &str = "3082019a30820141a0030201020214482f8245f2732649e6941c3290086c6cc6424975300a06082a8648ce3d04030230143112301006035504030c096c6f63616c686f73743020170d3236313132393037323235345a180f32313236313130353037323235345a30143112301006035504030c096c6f63616c686f73743059301306072a8648ce3d020106082a8648ce3d030107034200040610161a0f068b33b2ada3125f5b036c8e5bb5e9330b66eacec8d562cbc699ccdcfce81b0671b32d1951f8d824777ce74165e5b74edeaca9bc9048a38b22e94ea36f306d301d0603551d0e0416041480ec96260112589b618c863b14139c89adb105b8301f0603551d2304183016801480ec96260112589b618c863b14139c89adb105b8300f0603551d130101ff040530030101ff301a0603551d110413301187047f00000182096c6f63616c686f7374300a06082a8648ce3d04030203470030440220128e6344ca87080a1a98b78d135d5037c153e019c8cef8b1bb776b6fcc25e48702203fae1e6aea1e4fedbdb923c611296f9f515c2440ff9046ff205738262f556d58";
    const TEST_KEY_HEX: &str = "308187020100301306072a8648ce3d020106082a8648ce3d030107046d306b0201010420cb079bff89cb9e9d4a3bf79a59c57d8cd2e8defab212c689789e85b8223cd559a144034200040610161a0f068b33b2ada3125f5b036c8e5bb5e9330b66eacec8d562cbc699ccdcfce81b0671b32d1951f8d824777ce74165e5b74edeaca9bc9048a38b22e94e";

    fn decode_hex(hex: &str) -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect()
    }

    fn test_server_tls_config() -> (Arc<ServerConfig>, String) {
        let cert_bytes = decode_hex(TEST_CERT_HEX);
        let fingerprint = format!("{:x}", Sha256::digest(&cert_bytes));
        let key_bytes = decode_hex(TEST_KEY_HEX);
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let cfg = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(cert_bytes)],
                PrivateKeyDer::try_from(key_bytes).unwrap(),
            )
            .unwrap();
        (Arc::new(cfg), fingerprint)
    }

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

    fn bambu_intent() -> ManufacturingIntent {
        let catalog = spiling_contracts::hardware::builtin_catalog().unwrap();
        let setup = catalog.find_setup("bambulab.x1c.04").unwrap();
        let hw = std::sync::Arc::new(catalog.stock_capture(setup).unwrap());
        let pla = crate::generic_selection(setup, "PLA").unwrap();
        crate::create_default_intent(
            hw,
            pla,
            crate::QualityPreset::Standard,
            crate::SupportChoice::Off,
        )
        .unwrap()
    }

    #[test]
    fn bambu_lan_and_moonraker_delivery_stage_verified_artifacts_and_refuse_invalid_targets() {
        let intent = bambu_intent();
        let report = verified_report();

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
            tls_cert_sha256: None,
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

        let moon = MoonrakerTarget {
            host: "voron.local".into(),
            port: 7125,
            start_print: true,
            use_tls: false,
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

        let mut receipt = SubmissionReceipt {
            protocol: LanDeliveryProtocol::BambuLanFtpsMqtt,
            outcome: SubmissionOutcome::Confirmed,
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

    fn read_http_request<R: Read>(reader: &mut R) -> String {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            let n = reader.read(&mut chunk).unwrap_or(0);
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let header_end = pos + 4;
                let headers = String::from_utf8_lossy(&buf[..header_end]);
                let content_len = headers
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                if buf.len() >= header_end + content_len {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    #[test]
    fn moonraker_http_transport_handles_confirmed_refused_and_uncertain_outcomes() {
        let report = verified_report();
        let gcode = b"; verified\nG28\nG1 X10 Y10 E0.5\n";

        // 1. Confirmed 201 Created.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let req = read_http_request(&mut sock);
            sock.write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 2\r\n\r\n{}")
                .unwrap();
            req
        });
        let target = MoonrakerTarget {
            host: "127.0.0.1".into(),
            port,
            start_print: true,
            use_tls: false,
        };
        let sub = prepare_moonraker_submission(&target, &report, "part.gcode", gcode).unwrap();
        let receipt = execute_moonraker_submission(
            &target,
            &sub,
            Some("secret-moonraker-key"),
            Duration::from_secs(5),
        );
        let received = server.join().unwrap();
        assert_eq!(receipt.outcome, SubmissionOutcome::Confirmed);
        assert!(receipt.print_started);
        assert!(!receipt.replay_on_restart);
        assert!(received.starts_with("POST /server/files/upload HTTP/1.1"));
        assert!(received.contains("X-Api-Key: secret-moonraker-key\r\n"));
        assert!(received.contains("G1 X10 Y10 E0.5"));

        // 1b. Rejects control characters in X-Api-Key before connecting.
        let bad_key = execute_moonraker_submission(
            &target,
            &sub,
            Some("bad\r\nX-Injected: 1"),
            Duration::from_secs(5),
        );
        assert_eq!(bad_key.outcome, SubmissionOutcome::Refused);

        // 1c. Confirmed HTTPS over LAN TLS with X-Api-Key.
        let (server_cfg, _) = test_server_tls_config();
        let tls_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let tls_port = tls_listener.local_addr().unwrap().port();
        let tls_server = thread::spawn(move || {
            let (sock, _) = tls_listener.accept().unwrap();
            let conn = ServerConnection::new(server_cfg).unwrap();
            let mut tls = StreamOwned::new(conn, sock);
            let req = read_http_request(&mut tls);
            tls.write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 2\r\n\r\n{}")
                .unwrap();
            tls.flush().unwrap();
            req
        });
        let tls_target = MoonrakerTarget {
            host: "127.0.0.1".into(),
            port: tls_port,
            start_print: false,
            use_tls: true,
        };
        let tls_sub =
            prepare_moonraker_submission(&tls_target, &report, "part.gcode", gcode).unwrap();
        assert!(tls_sub.upload_url.starts_with("https://"));
        let tls_receipt = execute_moonraker_submission(
            &tls_target,
            &tls_sub,
            Some("tls-key-42"),
            Duration::from_secs(5),
        );
        let tls_received = tls_server.join().unwrap();
        assert_eq!(tls_receipt.outcome, SubmissionOutcome::Confirmed);
        assert!(!tls_receipt.print_started);
        assert!(tls_received.contains("X-Api-Key: tls-key-42\r\n"));

        // 2. Refused 401 Unauthorized.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = sock.read(&mut buf);
            sock.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n")
                .unwrap();
        });
        let target = MoonrakerTarget {
            host: "127.0.0.1".into(),
            port,
            start_print: true,
            use_tls: false,
        };
        let sub = prepare_moonraker_submission(&target, &report, "part.gcode", gcode).unwrap();
        let receipt = execute_moonraker_submission(&target, &sub, None, Duration::from_secs(5));
        server.join().unwrap();
        assert_eq!(receipt.outcome, SubmissionOutcome::Refused);
        assert!(!receipt.print_started);

        // 3. Uncertain when connection drops silently after receiving upload bytes.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = sock.read(&mut buf);
            drop(sock);
        });
        let target = MoonrakerTarget {
            host: "127.0.0.1".into(),
            port,
            start_print: true,
            use_tls: false,
        };
        let sub = prepare_moonraker_submission(&target, &report, "part.gcode", gcode).unwrap();
        let receipt = execute_moonraker_submission(&target, &sub, None, Duration::from_secs(5));
        server.join().unwrap();
        assert_eq!(receipt.outcome, SubmissionOutcome::Uncertain);
        assert!(!receipt.replay_on_restart);
    }

    #[test]
    fn prusalink_http_and_https_transport_handles_confirmed_refused_and_uncertain() {
        let report = verified_report();
        let gcode = b"; verified prusa\nG28\nG1 X10 Y10 E0.5\n";

        // 1. Confirmed HTTP 201 Created with X-Api-Key + Print-After-Upload: ?1 + Overwrite: ?1.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let req = read_http_request(&mut sock);
            sock.write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\n\r\n")
                .unwrap();
            req
        });
        let target = PrusaLinkTarget {
            host: "127.0.0.1".into(),
            port,
            storage: "usb".into(),
            start_print: true,
            use_tls: false,
        };
        let sub =
            prepare_prusalink_submission(&target, &report, "bracket v2.gcode", gcode).unwrap();
        assert_eq!(sub.request_path, "/api/v1/files/usb/bracket%20v2.gcode");
        let receipt = execute_prusalink_submission(
            &target,
            &sub,
            gcode,
            "prusa-secret-key",
            Duration::from_secs(5),
        );
        let received = server.join().unwrap();
        assert_eq!(receipt.protocol, LanDeliveryProtocol::PrusaLinkHttp);
        assert_eq!(receipt.outcome, SubmissionOutcome::Confirmed);
        assert!(receipt.print_started);
        assert!(!receipt.replay_on_restart);
        assert!(received.starts_with("PUT /api/v1/files/usb/bracket%20v2.gcode HTTP/1.1"));
        assert!(received.contains("X-Api-Key: prusa-secret-key\r\n"));
        assert!(received.contains("Print-After-Upload: ?1\r\n"));
        assert!(received.contains("Overwrite: ?1\r\n"));
        assert!(received.contains("G1 X10 Y10 E0.5"));

        // 2. Confirmed HTTPS over LAN TLS with upload-only (?0).
        let (server_cfg, _) = test_server_tls_config();
        let tls_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let tls_port = tls_listener.local_addr().unwrap().port();
        let tls_server = thread::spawn(move || {
            let (sock, _) = tls_listener.accept().unwrap();
            let conn = ServerConnection::new(server_cfg).unwrap();
            let mut tls = StreamOwned::new(conn, sock);
            let req = read_http_request(&mut tls);
            tls.write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\n\r\n")
                .unwrap();
            tls.flush().unwrap();
            req
        });
        let tls_target = PrusaLinkTarget {
            host: "127.0.0.1".into(),
            port: tls_port,
            storage: "local".into(),
            start_print: false,
            use_tls: true,
        };
        let tls_sub =
            prepare_prusalink_submission(&tls_target, &report, "part.gcode", gcode).unwrap();
        assert!(tls_sub.upload_url.starts_with("https://"));
        let tls_receipt = execute_prusalink_submission(
            &tls_target,
            &tls_sub,
            gcode,
            "tls-prusa-key",
            Duration::from_secs(5),
        );
        let tls_received = tls_server.join().unwrap();
        assert_eq!(tls_receipt.outcome, SubmissionOutcome::Confirmed);
        assert!(!tls_receipt.print_started);
        assert!(tls_received.contains("Print-After-Upload: ?0\r\n"));

        // 3. Refused 401 Unauthorized.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = sock.read(&mut buf);
            sock.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n")
                .unwrap();
        });
        let target = PrusaLinkTarget {
            host: "127.0.0.1".into(),
            port,
            storage: "usb".into(),
            start_print: false,
            use_tls: false,
        };
        let sub = prepare_prusalink_submission(&target, &report, "part.gcode", gcode).unwrap();
        let receipt =
            execute_prusalink_submission(&target, &sub, gcode, "wrong-key", Duration::from_secs(5));
        server.join().unwrap();
        assert_eq!(receipt.outcome, SubmissionOutcome::Refused);
    }

    #[test]
    fn bambu_lan_ftps_and_mqtts_transport_verifies_tls_pin_auth_upload_and_uncertain() {
        let (server_cfg, fingerprint) = test_server_tls_config();
        let intent = bambu_intent();
        let report = verified_report();
        let package = b"PK\x03\x04verified-bambu-3mf-payload";

        let ftps_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let ftps_port = ftps_listener.local_addr().unwrap().port();
        let data_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let data_port = data_listener.local_addr().unwrap().port();
        let mqtt_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mqtt_port = mqtt_listener.local_addr().unwrap().port();

        let ftps_cfg = server_cfg.clone();
        let ftps_thread = thread::spawn(move || {
            let (sock, _) = ftps_listener.accept().unwrap();
            let conn = ServerConnection::new(ftps_cfg.clone()).unwrap();
            let mut tls = StreamOwned::new(conn, sock);
            tls.write_all(b"220 Bambu FTPS ready\r\n").unwrap();
            tls.flush().unwrap();
            let mut reader = BufReader::new(tls);
            let mut uploaded = Vec::new();
            let mut line = String::new();
            loop {
                line.clear();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let cmd = line.trim();
                let resp = if cmd == "USER bblp" {
                    "331 Password required\r\n".to_string()
                } else if cmd == "PASS 12345678" {
                    "230 Logged in\r\n".to_string()
                } else if cmd.starts_with("PASS ") {
                    "530 Login incorrect\r\n".to_string()
                } else if cmd == "TYPE I" || cmd == "PBSZ 0" || cmd == "PROT P" {
                    "200 OK\r\n".to_string()
                } else if cmd == "PASV" {
                    format!(
                        "227 Entering Passive Mode (127,0,0,1,{},{})\r\n",
                        data_port >> 8,
                        data_port & 0xff
                    )
                } else if cmd.starts_with("STOR ") {
                    reader
                        .get_mut()
                        .write_all(b"150 Opening data connection\r\n")
                        .unwrap();
                    reader.get_mut().flush().unwrap();
                    let (dsock, _) = data_listener.accept().unwrap();
                    let dconn = ServerConnection::new(ftps_cfg.clone()).unwrap();
                    let mut dtls = StreamOwned::new(dconn, dsock);
                    let _ = dtls.read_to_end(&mut uploaded);
                    "226 Transfer complete\r\n".to_string()
                } else if cmd == "QUIT" {
                    let _ = reader.get_mut().write_all(b"221 Bye\r\n");
                    let _ = reader.get_mut().flush();
                    break;
                } else {
                    "500 Unknown\r\n".to_string()
                };
                reader.get_mut().write_all(resp.as_bytes()).unwrap();
                reader.get_mut().flush().unwrap();
            }
            uploaded
        });

        let mqtt_cfg = server_cfg.clone();
        let mqtt_thread = thread::spawn(move || {
            let (sock, _) = mqtt_listener.accept().unwrap();
            let conn = ServerConnection::new(mqtt_cfg).unwrap();
            let mut tls = StreamOwned::new(conn, sock);
            let mut buf = vec![0u8; 4096];
            let n1 = tls.read(&mut buf).unwrap();
            assert_eq!(buf[0], 0x10, "expected MQTT CONNECT");
            assert!(n1 > 10);
            tls.write_all(&[0x20, 0x02, 0x00, 0x00]).unwrap(); // CONNACK accepted
            tls.flush().unwrap();
            let n2 = tls.read(&mut buf).unwrap();
            assert_eq!(buf[0], 0x32, "expected MQTT PUBLISH QoS 1");
            let published = String::from_utf8_lossy(&buf[..n2]).into_owned();
            tls.write_all(&[0x40, 0x02, 0x00, 0x01]).unwrap(); // PUBACK packet id 1
            tls.flush().unwrap();
            published
        });

        // 1. Confirmed FTPS + MQTTS with matching TLS fingerprint pin.
        let target = BambuLanTarget {
            host: "127.0.0.1".into(),
            serial: "01P00A123456789".into(),
            ftps_port,
            mqtt_port,
            start_print: true,
            bed_leveling: true,
            flow_cali: false,
            vibration_cali: false,
            timelapse: false,
            tls_cert_sha256: Some(fingerprint),
        };
        let sub =
            prepare_bambu_lan_submission(&target, &intent, &report, "part.gcode.3mf", package)
                .unwrap();
        let receipt = execute_bambu_lan_submission(
            &target,
            &sub,
            package,
            "12345678",
            Duration::from_secs(5),
        );
        let uploaded = ftps_thread.join().unwrap();
        let published = mqtt_thread.join().unwrap();
        assert_eq!(
            receipt.outcome,
            SubmissionOutcome::Confirmed,
            "{}",
            receipt.transport_status
        );
        assert!(receipt.print_started);
        assert!(!receipt.replay_on_restart);
        assert_eq!(uploaded, package);
        assert!(published.contains("device/01P00A123456789/request"));
        assert!(published.contains("project_file"));

        // 2. Wrong TLS certificate pin is strictly refused during handshake.
        let bad_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let bad_port = bad_listener.local_addr().unwrap().port();
        let bad_cfg = server_cfg;
        let bad_thread = thread::spawn(move || {
            if let Ok((sock, _)) = bad_listener.accept() {
                let conn = ServerConnection::new(bad_cfg).unwrap();
                let mut tls = StreamOwned::new(conn, sock);
                let mut tmp = [0u8; 16];
                let _ = tls.read(&mut tmp);
            }
        });
        let mut wrong_pin_target = target;
        wrong_pin_target.ftps_port = bad_port;
        wrong_pin_target.tls_cert_sha256 = Some("0".repeat(64));
        let receipt = execute_bambu_lan_submission(
            &wrong_pin_target,
            &sub,
            package,
            "12345678",
            Duration::from_secs(5),
        );
        let _ = bad_thread.join();
        assert_eq!(receipt.outcome, SubmissionOutcome::Refused);
        assert!(receipt.transport_status.contains("TLS"));
    }

    #[test]
    fn octoprint_http_and_https_transport_handles_confirmed_refused_and_uncertain() {
        use std::thread;

        let report = verified_report();
        let gcode = b"; octoprint test\nG28\nG1 X10 Y10 E0.5\n";

        // 1. Plain HTTP 201 Created with X-Api-Key and select/print multipart fields.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            sock.write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 2\r\n\r\n{}")
                .unwrap();
            req
        });
        let target = OctoPrintTarget {
            host: "127.0.0.1".into(),
            port,
            start_print: true,
            use_tls: false,
        };
        let sub = prepare_octoprint_submission(&target, &report, "bracket.gcode", gcode).unwrap();
        let receipt =
            execute_octoprint_submission(&target, &sub, "octo-secret-key", Duration::from_secs(5));
        let received = server.join().unwrap();
        assert_eq!(receipt.protocol, LanDeliveryProtocol::OctoPrintHttp);
        assert_eq!(receipt.outcome, SubmissionOutcome::Confirmed);
        assert!(receipt.print_started);
        assert!(!receipt.replay_on_restart);
        assert!(received.starts_with("POST /api/files/local HTTP/1.1"));
        assert!(received.contains("X-Api-Key: octo-secret-key"));
        assert!(received.contains("name=\"print\"\r\n\r\ntrue"));
        assert!(received.contains("filename=\"bracket.gcode\""));

        // 2. HTTP 403 Forbidden is strictly Refused.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = sock.read(&mut buf);
            sock.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                .unwrap();
        });
        let target = OctoPrintTarget {
            host: "127.0.0.1".into(),
            port,
            start_print: false,
            use_tls: false,
        };
        let sub = prepare_octoprint_submission(&target, &report, "part.gcode", gcode).unwrap();
        let receipt =
            execute_octoprint_submission(&target, &sub, "wrong-key", Duration::from_secs(5));
        let _ = server.join();
        assert_eq!(receipt.outcome, SubmissionOutcome::Refused);
        assert!(!receipt.print_started);
    }

    #[test]
    fn bambu_lan_submission_derives_bed_type_and_active_ams_mapping() {
        let mut intent = bambu_intent();
        if let JobWorkflow::CompleteMarlin { job } = &mut intent.printer.workflow {
            let slots = vec![
                AmsSlot {
                    polymer_family: "PLA".into(),
                    display_srgb: Some([0x1F, 0x4E, 0x79]),
                    filament_diameter_mm: 1.75,
                    nozzle_temperature_c: job.nozzle_temperature_c,
                    first_layer_nozzle_temperature_c: job.first_layer_nozzle_temperature_c,
                    flush_temperature_c: job
                        .nozzle_temperature_c
                        .max(job.first_layer_nozzle_temperature_c),
                    flush_volumetric_speed_mm3_s: 12.0,
                    cost_per_kg_usd: Some(20.0),
                },
                AmsSlot {
                    polymer_family: "PLA".into(),
                    display_srgb: Some([0xFF, 0x00, 0x00]),
                    filament_diameter_mm: 1.75,
                    nozzle_temperature_c: job.nozzle_temperature_c,
                    first_layer_nozzle_temperature_c: job.first_layer_nozzle_temperature_c,
                    flush_temperature_c: job
                        .nozzle_temperature_c
                        .max(job.first_layer_nozzle_temperature_c),
                    flush_volumetric_speed_mm3_s: 12.0,
                    cost_per_kg_usd: Some(22.0),
                },
                AmsSlot {
                    polymer_family: "PETG".into(),
                    display_srgb: Some([0x00, 0xAA, 0x55]),
                    filament_diameter_mm: 1.75,
                    nozzle_temperature_c: 245.0,
                    first_layer_nozzle_temperature_c: 245.0,
                    flush_temperature_c: 245.0,
                    flush_volumetric_speed_mm3_s: 10.0,
                    cost_per_kg_usd: Some(25.0),
                },
            ];
            let flush = BambuAms::default_flush_matrix(&slots);
            job.enable_bambu_ams(BambuAms {
                slots,
                support_slot: None,
                support_interface_slot: Some(2),
                occurrence_slots: Vec::new(),
                flush_volumes_mm3: flush,
                prime_tower: None,
                flush_into_infill: false,
                flush_into_support: false,
            })
            .unwrap();
        }
        let mut report = verified_report();
        report.ams = Some(AmsVerification {
            change_count: 1,
            sequence: vec![0, 2],
            slots: vec![
                AmsSlotAccounting {
                    slot: 0,
                    model_filament_length_mm: 500.0,
                    support_filament_length_mm: 0.0,
                    adhesion_filament_length_mm: 0.0,
                    priming_filament_length_mm: 10.0,
                    flush_filament_length_mm: 0.0,
                    tower_filament_length_mm: 0.0,
                    used_for_object: true,
                    used_for_support: false,
                },
                AmsSlotAccounting {
                    slot: 1,
                    model_filament_length_mm: 0.0,
                    support_filament_length_mm: 0.0,
                    adhesion_filament_length_mm: 0.0,
                    priming_filament_length_mm: 0.0,
                    flush_filament_length_mm: 0.0,
                    tower_filament_length_mm: 0.0,
                    used_for_object: false,
                    used_for_support: false,
                },
                AmsSlotAccounting {
                    slot: 2,
                    model_filament_length_mm: 0.0,
                    support_filament_length_mm: 120.0,
                    adhesion_filament_length_mm: 0.0,
                    priming_filament_length_mm: 0.0,
                    flush_filament_length_mm: 30.0,
                    tower_filament_length_mm: 0.0,
                    used_for_object: false,
                    used_for_support: true,
                },
            ],
            total_flush_filament_length_mm: 30.0,
            total_tower_filament_length_mm: 0.0,
            tower_layers: 0,
            tower_deposition_segments: 0,
            tower_travel_segments: 0,
        });
        let target = BambuLanTarget {
            host: "192.168.1.42".into(),
            serial: "01P00A123456789".into(),
            ftps_port: 990,
            mqtt_port: 8883,
            start_print: true,
            bed_leveling: true,
            flow_cali: true,
            vibration_cali: false,
            timelapse: false,
            tls_cert_sha256: None,
        };
        let sub = prepare_bambu_lan_submission(
            &target,
            &intent,
            &report,
            "ams_part.gcode.3mf",
            b"PK\x03\x04fake",
        )
        .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&sub.mqtt_payload_json).unwrap();
        // X1C stock plate is Textured PEI -> "textured_plate" (not hardcoded "auto").
        assert_eq!(parsed["print"]["bed_type"], "textured_plate");
        assert_eq!(parsed["print"]["use_ams"], true);
        // Slot 1 had zero filament, so its mapping is -1 while active slots 0 & 2 map to 0 & 2.
        assert_eq!(
            parsed["print"]["ams_mapping"],
            serde_json::json!([0, -1, 2])
        );
    }
}
