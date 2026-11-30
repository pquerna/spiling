// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0

//! Firmware delivery packages: the verified program wrapped in the container
//! a printer's firmware consumes (Bambu Lab `.gcode.3mf`). The engine writes
//! and independently re-reads the package after replay verification; the
//! descriptor binds it to the bundle and program it carries. A package that
//! opens is not physical printability.
use super::*;
use crate::ArtifactView;

pub const BAMBU_PACKAGE_MEDIA_TYPE: &str = "application/x-spiling-bambu-gcode-3mf";
/// Representation width of one package: the program plus bounded metadata
/// and thumbnails (deflate never grows the program by more than a few
/// bytes per 64 KiB block).
pub const MAX_DELIVERY_PACKAGE_BYTES: u64 = MAX_MANUFACTURING_PROGRAM_BYTES as u64 + (64 << 20);
/// The one plate member a Bambu package carries.
pub const BAMBU_PLATE_GCODE: &str = "Metadata/plate_1.gcode";

#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryPackageFormat {
    /// OPC/3MF archive with one sliced plate: `Metadata/plate_1.gcode`, its
    /// MD5, plate/slice/model/project metadata and thumbnails.
    BambuGcode3mfV1,
}
impl DeliveryPackageFormat {
    pub fn media_type(self) -> &'static str {
        match self {
            Self::BambuGcode3mfV1 => BAMBU_PACKAGE_MEDIA_TYPE,
        }
    }
    pub fn extension(self) -> &'static str {
        match self {
            Self::BambuGcode3mfV1 => ".gcode.3mf",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct DeliveryPackageInfo {
    pub format: DeliveryPackageFormat,
    pub bundle_hash: SourceHash,
    pub program_hash: SourceHash,
    /// Uppercase hexadecimal MD5 of the embedded program, as the package's
    /// checksum member stores it.
    pub program_md5: String,
    /// Package members in archive order.
    pub members: Vec<String>,
    /// Package checks the independent reader performed, in order.
    pub checks: Vec<String>,
}
const MAX_MEMBERS: usize = 32;
const MAX_CHECKS: usize = 64;
impl DeliveryPackageInfo {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        if self.program_md5.len() != 32
            || !self
                .program_md5
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(&b))
        {
            return Err(invalid(
                "package MD5 must be 32 uppercase hexadecimal digits",
            ));
        }
        if self.members.is_empty()
            || self.members.len() > MAX_MEMBERS
            || self.checks.len() > MAX_CHECKS
            || self.members.iter().chain(&self.checks).any(|m| {
                m.is_empty() || m.len() > 256 || !m.bytes().all(|b| (0x20..0x7f).contains(&b))
            })
        {
            return Err(invalid("package member or check list is malformed"));
        }
        match self.format {
            DeliveryPackageFormat::BambuGcode3mfV1
                if self.members.iter().any(|m| m == BAMBU_PLATE_GCODE) => {}
            DeliveryPackageFormat::BambuGcode3mfV1 => {
                return Err(invalid("Bambu package lacks its plate program member"));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct DeliveryPackageDescriptor {
    pub info: DeliveryPackageInfo,
    pub resource: ArtifactView,
}
impl DeliveryPackageDescriptor {
    pub fn validate_for_record(
        &self,
        record: &ManufacturingArtifactRecord,
    ) -> Result<(), ManufacturingError> {
        self.info.validate()?;
        record.validate()?;
        crate::native::validate_artifact_view(&self.resource, MAX_DELIVERY_PACKAGE_BYTES)
            .map_err(|e| invalid(&e))?;
        if self.resource.media_type != self.info.format.media_type()
            || self.info.bundle_hash != record.hash
            || self.info.program_hash != record.program.hash
        {
            return Err(invalid(
                "delivery package descriptor disagrees with the bundle record",
            ));
        }
        Ok(())
    }
}

/// Supported direct LAN printer delivery protocols.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LanDeliveryProtocol {
    BambuLanFtpsMqtt,
    KlipperMoonrakerHttp,
    PrusaLinkHttp,
    OctoPrintHttp,
}

/// Transport delivery outcome for an explicit LAN print submission.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SubmissionOutcome {
    /// Printer acknowledged receipt (HTTP 2xx or FTPS 226 + optional MQTT PUBACK).
    Confirmed,
    /// Printer refused auth/request or connection failed before bytes were sent.
    Refused,
    /// Timeout or disconnect occurred AFTER payload bytes were written;
    /// physical printer state is uncertain and must NEVER be auto-replayed.
    Uncertain,
}

/// Explicit Bambu Lab LAN-mode printer endpoint (FTPS port 990 + MQTTS port 8883).
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BambuLanTarget {
    /// Printer LAN IP address (RFC 1918 / ULA / link-local / loopback) or `.local` hostname.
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
    /// Optional lowercase 64-hex SHA-256 fingerprint pin of the printer's self-signed TLS cert.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_cert_sha256: Option<String>,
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
            return Err(invalid(
                "Bambu LAN target requires an alphanumeric printer serial number",
            ));
        }
        if self.ftps_port == 0 || self.mqtt_port == 0 {
            return Err(invalid("Bambu LAN ports must be non-zero"));
        }
        if let Some(pin) = &self.tls_cert_sha256
            && (pin.len() != 64 || !pin.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(invalid(
                "Bambu LAN TLS certificate pin must be 64 hexadecimal SHA-256 characters",
            ));
        }
        Ok(())
    }
}

/// Explicit Klipper / Moonraker LAN HTTP(S) upload endpoint.
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MoonrakerTarget {
    /// Moonraker LAN IP address (RFC 1918 / ULA / link-local / loopback) or `.local` hostname.
    pub host: String,
    /// Moonraker HTTP(S) port (typically 7125, 80, or 443).
    pub port: u16,
    /// Start printing immediately after upload (`print=true`).
    pub start_print: bool,
    /// Connect over HTTPS (TLS) instead of plain HTTP (e.g. behind nginx/Caddy on LAN).
    pub use_tls: bool,
}

impl MoonrakerTarget {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        validate_lan_host(&self.host)?;
        if self.port == 0 {
            return Err(invalid("Moonraker port must be non-zero"));
        }
        Ok(())
    }
}

/// Explicit PrusaLink LAN HTTP(S) upload endpoint (`PUT /api/v1/files/<storage>/<filename>`).
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PrusaLinkTarget {
    /// Printer LAN IP address (RFC 1918 / ULA / link-local / loopback) or `.local` hostname.
    pub host: String,
    /// PrusaLink HTTP(S) port (typically 80 or 443).
    pub port: u16,
    /// PrusaLink storage root (`usb` on MK4/MK4S/CORE One/MINI+/XL or `local`).
    pub storage: String,
    /// Start printing immediately after upload (`Print-After-Upload: ?1`).
    pub start_print: bool,
    /// Connect over HTTPS (TLS) instead of plain HTTP.
    pub use_tls: bool,
}

impl PrusaLinkTarget {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        validate_lan_host(&self.host)?;
        if self.port == 0 {
            return Err(invalid("PrusaLink port must be non-zero"));
        }
        if !matches!(self.storage.as_str(), "usb" | "local") {
            return Err(invalid("PrusaLink storage must be \"usb\" or \"local\""));
        }
        Ok(())
    }
}

/// Explicit OctoPrint LAN HTTP(S) upload endpoint (`POST /api/files/local`).
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct OctoPrintTarget {
    /// OctoPrint LAN IP address (RFC 1918 / ULA / link-local / loopback) or `.local` hostname.
    pub host: String,
    /// OctoPrint HTTP(S) port (typically 80, 443, or 5000).
    pub port: u16,
    /// Select and start printing immediately after upload (`select=true&print=true`).
    pub start_print: bool,
    /// Connect over HTTPS (TLS) instead of plain HTTP.
    pub use_tls: bool,
}

impl OctoPrintTarget {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        validate_lan_host(&self.host)?;
        if self.port == 0 {
            return Err(invalid("OctoPrint port must be non-zero"));
        }
        Ok(())
    }
}

/// Durable receipt recorded for an explicit user-triggered LAN print submission.
/// Never auto-replayed on restart.
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SubmissionReceipt {
    pub protocol: LanDeliveryProtocol,
    pub outcome: SubmissionOutcome,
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
            return Err(invalid(
                "printer submissions must never replay automatically on restart",
            ));
        }
        if self.endpoint.trim().is_empty()
            || self.filename.trim().is_empty()
            || self.artifact_md5.len() != 32
            || !self.artifact_md5.bytes().all(|b| b.is_ascii_hexdigit())
            || self.payload_bytes == 0
        {
            return Err(invalid(
                "incomplete or malformed printer submission receipt",
            ));
        }
        Ok(())
    }
}

/// Validate that a resolved IP address stays strictly on a private/link-local/loopback LAN.
pub fn validate_lan_ip(ip: std::net::IpAddr) -> Result<(), ManufacturingError> {
    let allowed = match ip {
        std::net::IpAddr::V4(v4) => v4.is_private() || v4.is_loopback() || v4.is_link_local(),
        std::net::IpAddr::V6(v6) => {
            v6.is_loopback()
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    };
    if !allowed {
        return Err(invalid(
            "direct LAN delivery accepts only private RFC1918/ULA, link-local, or loopback addresses",
        ));
    }
    Ok(())
}

/// Validate a user-supplied LAN printer host string (private IP, `localhost`, or `.local`).
pub fn validate_lan_host(host: &str) -> Result<(), ManufacturingError> {
    let trimmed = host.trim();
    if trimmed.is_empty() || trimmed != host || trimmed.len() > 253 {
        return Err(invalid(
            "LAN printer host must be a non-empty trimmed IP or .local hostname",
        ));
    }
    if let Ok(ip) = trimmed.parse::<std::net::IpAddr>() {
        return validate_lan_ip(ip);
    }
    if trimmed.eq_ignore_ascii_case("localhost")
        || (trimmed.ends_with(".local")
            && trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.'))
    {
        return Ok(());
    }
    Err(invalid(
        "direct LAN delivery host must be a private LAN IP, localhost, or .local mDNS hostname",
    ))
}
