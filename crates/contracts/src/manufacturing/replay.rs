// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0

//! SPLR schema 8 integer-tick admission. Associations are nominal plan data, not measurements.
use super::*;
use crate::ArtifactView;

/// Byte ceiling of one replay display artifact. It is charged to the native
/// durable-storage reservation with the bundle and program; a job whose
/// motion exceeds it omits display events rather than failing verification.
pub const MAX_REPLAY_DISPLAY_BYTES: u32 = 1 << 30;
/// Maximum independently indexed record span; pages are raw SPLR records,
/// never standalone SPLR streams.
pub const REPLAY_PAGE_EVENTS: u32 = 65_536;
pub const REPLAY_HEADER_BYTES: usize = 96;
/// Fixed wire size of one SPLR v8 integer-tick motion record (zero floats).
pub const REPLAY_RECORD_BYTES: usize = 52;
/// Records that fit [`MAX_REPLAY_DISPLAY_BYTES`].
pub const MAX_REPLAY_EVENTS: u32 =
    (MAX_REPLAY_DISPLAY_BYTES - REPLAY_HEADER_BYTES as u32) / REPLAY_RECORD_BYTES as u32;
pub const REPLAY_SCHEMA_VERSION: u32 = 8;
/// Record offset of the `u32` 1-based G-code line number.
pub const REPLAY_LINE_OFFSET: usize = 24;
/// Record offset of the `u16` active tool (0 or 1).
pub const REPLAY_TOOL_OFFSET: usize = 28;
/// Record offset of the `u8` event kind (0..=15).
pub const REPLAY_KIND_OFFSET: usize = 30;
/// Record offset of the `u8` event flags.
pub const REPLAY_FLAGS_OFFSET: usize = 31;
/// Record offset of the `u32` owner tag.
pub const REPLAY_OWNER_OFFSET: usize = 44;
/// Record offset of the `u32` scheduled layer index.
pub const REPLAY_LAYER_OFFSET: usize = 48;
/// Layer index reserved for lifecycle records; scheduled layers use every
/// other `u32` value.
pub const REPLAY_LIFECYCLE_LAYER: u32 = u32::MAX;
/// Scale factor for `E` ticks stored in SPLR v8 (`10^-8 mm` = `10 pm`).
pub const REPLAY_E_TICKS_PER_MM: i64 = 100_000_000;
/// Maximum allowed `|physical_z_upper_nm - z_um * 1000|` (`0.5 µm` = `500 nm`).
pub const REPLAY_MAX_UPPER_Z_DELTA_NM: i32 = 500;

/// One decoded SPLR v8 integer-tick motion record (52 bytes little-endian).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplayRecord {
    /// Commanded Cartesian position in `1 µm` (`10^-3 mm`) ticks (`±2,147 m`).
    pub position_um: [i32; 3],
    /// Cumulative filament coordinate in `10^-8 mm` (`10 pm`) ticks.
    pub e_e8: i64,
    /// Commanded feedrate in `0.1 mm/min` ticks (`0` for tool epochs).
    pub feed_dmm: u32,
    /// 1-based source G-code line number.
    pub line: u32,
    /// Active tool index (`0` or `1`).
    pub tool: u16,
    /// Event kind (`0..=15`).
    pub kind: u8,
    /// Bit 0: motion segment from previous record; Bit 1: nominal association present.
    pub flags: u8,
    /// Nominal bead width in `1 nm` ticks (`0` when unassociated).
    pub width_nm: u32,
    /// `physical_z_lower_nm - position_um[2] * 1000` (`0` when unassociated).
    pub phys_z_lo_delta_nm: i32,
    /// `physical_z_upper_nm - position_um[2] * 1000` (`0` when unassociated).
    pub phys_z_hi_delta_nm: i32,
    /// Deposition owner tag (`u32::MAX` none / `MAX-1` skin / `MAX-2` wall / `0..` region).
    pub owner: u32,
    /// Scheduled layer index or [`REPLAY_LIFECYCLE_LAYER`].
    pub layer: u32,
}

impl ReplayRecord {
    pub fn encode(&self) -> [u8; REPLAY_RECORD_BYTES] {
        let mut out = [0u8; REPLAY_RECORD_BYTES];
        out[0..4].copy_from_slice(&self.position_um[0].to_le_bytes());
        out[4..8].copy_from_slice(&self.position_um[1].to_le_bytes());
        out[8..12].copy_from_slice(&self.position_um[2].to_le_bytes());
        out[12..20].copy_from_slice(&self.e_e8.to_le_bytes());
        out[20..24].copy_from_slice(&self.feed_dmm.to_le_bytes());
        out[24..28].copy_from_slice(&self.line.to_le_bytes());
        out[28..30].copy_from_slice(&self.tool.to_le_bytes());
        out[30] = self.kind;
        out[31] = self.flags;
        out[32..36].copy_from_slice(&self.width_nm.to_le_bytes());
        out[36..40].copy_from_slice(&self.phys_z_lo_delta_nm.to_le_bytes());
        out[40..44].copy_from_slice(&self.phys_z_hi_delta_nm.to_le_bytes());
        out[44..48].copy_from_slice(&self.owner.to_le_bytes());
        out[48..52].copy_from_slice(&self.layer.to_le_bytes());
        out
    }

    pub fn decode(record: &[u8; REPLAY_RECORD_BYTES]) -> Self {
        Self {
            position_um: [
                i32::from_le_bytes(record[0..4].try_into().unwrap()),
                i32::from_le_bytes(record[4..8].try_into().unwrap()),
                i32::from_le_bytes(record[8..12].try_into().unwrap()),
            ],
            e_e8: i64::from_le_bytes(record[12..20].try_into().unwrap()),
            feed_dmm: u32::from_le_bytes(record[20..24].try_into().unwrap()),
            line: u32::from_le_bytes(record[24..28].try_into().unwrap()),
            tool: u16::from_le_bytes(record[28..30].try_into().unwrap()),
            kind: record[30],
            flags: record[31],
            width_nm: u32::from_le_bytes(record[32..36].try_into().unwrap()),
            phys_z_lo_delta_nm: i32::from_le_bytes(record[36..40].try_into().unwrap()),
            phys_z_hi_delta_nm: i32::from_le_bytes(record[40..44].try_into().unwrap()),
            owner: u32::from_le_bytes(record[44..48].try_into().unwrap()),
            layer: u32::from_le_bytes(record[48..52].try_into().unwrap()),
        }
    }

    pub fn position_mm(&self) -> [f64; 3] {
        [
            f64::from(self.position_um[0]) / 1_000.0,
            f64::from(self.position_um[1]) / 1_000.0,
            f64::from(self.position_um[2]) / 1_000.0,
        ]
    }

    /// Position relative to an integer-micrometer scene origin, avoiding
    /// single-precision cancellation in GPU vertex buffers.
    pub fn position_relative_f32(&self, origin_um: [i32; 3]) -> [f32; 3] {
        [
            (i64::from(self.position_um[0]) - i64::from(origin_um[0])) as f32 * 1e-3,
            (i64::from(self.position_um[1]) - i64::from(origin_um[1])) as f32 * 1e-3,
            (i64::from(self.position_um[2]) - i64::from(origin_um[2])) as f32 * 1e-3,
        ]
    }

    pub fn e_mm(&self) -> f64 {
        self.e_e8 as f64 / REPLAY_E_TICKS_PER_MM as f64
    }

    pub fn feed_mm_per_min(&self) -> f64 {
        f64::from(self.feed_dmm) / 10.0
    }

    pub fn width_mm(&self) -> f64 {
        f64::from(self.width_nm) / 1_000_000.0
    }

    pub fn physical_z_nm(&self) -> [i64; 2] {
        let z_nm = i64::from(self.position_um[2]) * 1_000;
        [
            z_nm + i64::from(self.phys_z_lo_delta_nm),
            z_nm + i64::from(self.phys_z_hi_delta_nm),
        ]
    }

    pub fn physical_z_mm(&self) -> [f64; 2] {
        let [lo, hi] = self.physical_z_nm();
        [lo as f64 / 1_000_000.0, hi as f64 / 1_000_000.0]
    }

    pub fn height_mm(&self) -> f64 {
        (i64::from(self.phys_z_hi_delta_nm) - i64::from(self.phys_z_lo_delta_nm)) as f64
            / 1_000_000.0
    }

    pub fn has_segment(&self) -> bool {
        self.flags & 1 != 0
    }

    pub fn has_association(&self) -> bool {
        self.flags & 2 != 0
    }
}

/// Scheduled layer of one checked-size SPLR record.
pub fn replay_record_layer(record: &[u8; REPLAY_RECORD_BYTES]) -> u32 {
    u32::from_le_bytes(
        record[REPLAY_LAYER_OFFSET..REPLAY_LAYER_OFFSET + 4]
            .try_into()
            .expect("fixed record width"),
    )
}
/// Active tool of one checked-size SPLR record.
pub fn replay_record_tool(record: &[u8; REPLAY_RECORD_BYTES]) -> u32 {
    u32::from(u16::from_le_bytes(
        record[REPLAY_TOOL_OFFSET..REPLAY_TOOL_OFFSET + 2]
            .try_into()
            .expect("fixed record width"),
    ))
}
pub const REPLAY_MEDIA_TYPE: &str = "application/x-spiling-replay-motion";

#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum VerificationOutput {
    ReportOnly,
    ReportAndMotion,
    /// The report plus the firmware delivery package, when the printer's
    /// firmware takes one (Bambu Lab `.gcode.3mf`); other printers get the
    /// report only.
    ReportAndDeliveryPackage,
    /// Motion display and the delivery package (when the printer takes one).
    ReportMotionAndDeliveryPackage,
}
impl VerificationOutput {
    pub fn motion(self) -> bool {
        matches!(
            self,
            Self::ReportAndMotion | Self::ReportMotionAndDeliveryPackage
        )
    }
    pub fn delivery_package(self) -> bool {
        matches!(
            self,
            Self::ReportAndDeliveryPackage | Self::ReportMotionAndDeliveryPackage
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ManufacturingInspectionProvenance {
    pub project_id: ProjectId,
    pub input_revision: ProjectRevision,
    pub input_hash: SourceHash,
    pub surface_overlays: SurfaceOverlays,
    pub process_document: ProcessDocument,
    pub kernel: KernelIdentity,
    pub planner_version: String,
    pub emitter_version: String,
    pub verifier_version: String,
    pub workflow: JobWorkflow,
    #[serde(deserialize_with = "surface_inspections")]
    pub surface_color: Vec<SurfaceColorInspection>,
}
impl ManufacturingInspectionProvenance {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        match &self.workflow {
            JobWorkflow::DiagnosticBodyOnly => {}
            JobWorkflow::CompleteMarlin { job } => job.validate_declaration()?,
            JobWorkflow::FixedDualMarlin { job } => job.validate_declaration()?,
        }
        validate_surface_inspections(&self.surface_color, &self.workflow)?;
        self.surface_overlays
            .validate()
            .map_err(|e| invalid(&e.message))?;
        self.process_document
            .validate()
            .map_err(|e| invalid(&e.message))?;
        for value in [
            &self.kernel.name,
            &self.kernel.version,
            &self.kernel.revision,
            &self.planner_version,
            &self.emitter_version,
            &self.verifier_version,
        ] {
            label(value)?;
        }
        Ok(())
    }
    pub fn validate_for_record(
        &self,
        record: &ManufacturingArtifactRecord,
    ) -> Result<(), ManufacturingError> {
        self.validate()?;
        record.validate()?;
        if self.input_hash != record.input_hash {
            return Err(corrupt("inspection provenance input mismatch"));
        }
        match (&self.workflow, &record.summary.routing) {
            (JobWorkflow::FixedDualMarlin { job }, Some(routing))
                if job
                    .tools
                    .iter()
                    .zip(&routing.tools)
                    .all(|(declared, decoded)| declared.material.id == decoded.material_id) => {}
            (JobWorkflow::DiagnosticBodyOnly | JobWorkflow::CompleteMarlin { .. }, None) => {}
            _ => {
                return Err(corrupt(
                    "inspection workflow disagrees with captured routing",
                ));
            }
        }
        Ok(())
    }
}
impl From<&ManufacturingProvenance> for ManufacturingInspectionProvenance {
    fn from(p: &ManufacturingProvenance) -> Self {
        Self {
            project_id: p.project_id.clone(),
            input_revision: p.input_revision,
            input_hash: p.input_hash.clone(),
            surface_overlays: p.surface_overlays.clone(),
            process_document: p.process_document.clone(),
            kernel: p.kernel.clone(),
            planner_version: p.planner_version.clone(),
            emitter_version: p.emitter_version.clone(),
            verifier_version: p.verifier_version.clone(),
            workflow: p.intent.printer.workflow.clone(),
            surface_color: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ReplayDisplayInfo {
    pub schema_version: u32,
    pub bundle_hash: SourceHash,
    pub verifier_version: String,
    pub frame: PrinterCoordinateFrame,
    pub event_count: u32,
    pub deposition_count: u32,
    pub travel_count: u32,
    pub layer_count: u32,
    pub lifecycle_count: u32,
    pub process_count: u32,
    pub tool_epoch_count: u32,
    pub waste_count: u32,
    pub bounds_mm: AabbMm,
}
impl ReplayDisplayInfo {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        label(&self.verifier_version)?;
        self.bounds_mm.validate().map_err(|e| corrupt(&e.message))?;
        if self.schema_version != REPLAY_SCHEMA_VERSION
            || self.event_count == 0
            || self.event_count > MAX_REPLAY_EVENTS
            || self.deposition_count == 0
            || self.travel_count == 0
            || if self.tool_epoch_count == 0 {
                self.waste_count != 0 || !matches!(self.lifecycle_count, 0 | 4)
            } else {
                self.lifecycle_count != 2
                    || self.tool_epoch_count < self.layer_count + 1
                    || self.tool_epoch_count > self.layer_count.saturating_mul(2).saturating_add(1)
                    || self.layer_count.checked_mul(2) != Some(self.waste_count)
                    || self.waste_count >= self.deposition_count
                    || self
                        .tool_epoch_count
                        .checked_mul(2)
                        .and_then(|n| n.checked_sub(2))
                        != Some(self.process_count)
            }
            || self
                .deposition_count
                .checked_add(self.travel_count)
                .and_then(|n| n.checked_add(self.lifecycle_count))
                .and_then(|n| n.checked_add(self.process_count))
                .and_then(|n| n.checked_add(self.tool_epoch_count))
                != Some(self.event_count)
            || self.layer_count == 0
        {
            return Err(corrupt("invalid replay schema or counts"));
        }
        Ok(())
    }
    pub fn byte_count(&self) -> Result<u32, ManufacturingError> {
        self.validate()?;
        let bytes = (self.event_count as usize)
            .checked_mul(REPLAY_RECORD_BYTES)
            .and_then(|n| n.checked_add(REPLAY_HEADER_BYTES))
            .ok_or_else(|| resource("replay size overflow"))?;
        if bytes > MAX_REPLAY_DISPLAY_BYTES as usize {
            return Err(resource("replay byte limit exceeded"));
        }
        Ok(bytes as u32)
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ReplayDisplayDescriptor {
    #[serde(deserialize_with = "replay_pages")]
    pub pages: Vec<ReplayPage>,
    pub info: ReplayDisplayInfo,
    pub resource: ArtifactView,
}
fn replay_pages<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<ReplayPage>, D::Error> {
    bounded_vec::<D, _, { MAX_REPLAY_EVENTS.div_ceil(REPLAY_PAGE_EVENTS) as usize }>(d)
}
impl ReplayDisplayDescriptor {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        validate_replay_index(&self.pages, &self.info)?;
        let size =
            crate::native::validate_artifact_view(&self.resource, MAX_REPLAY_DISPLAY_BYTES as u64)
                .map_err(|e| corrupt(&e))?;
        if self.resource.media_type != REPLAY_MEDIA_TYPE
            || size != u64::from(self.info.byte_count()?)
        {
            return Err(corrupt("replay resource MIME or size mismatch"));
        }
        Ok(())
    }
    pub fn validate_for_record(
        &self,
        record: &ManufacturingArtifactRecord,
    ) -> Result<(), ManufacturingError> {
        self.validate()?;
        record.validate()?;
        if self.info.bundle_hash != record.hash
            || self.info.layer_count != record.summary.layers
            || self.info.deposition_count
                != record.summary.deposition_segments
                    + record.summary.support_deposition_segments
                    + record.summary.adhesion_deposition_segments
                    + self.info.waste_count
        {
            return Err(corrupt("replay descriptor disagrees with bundle record"));
        }
        match &record.summary.routing {
            None if self.info.tool_epoch_count == 0 && self.info.waste_count == 0 => {}
            Some(routing)
                if self.info.tool_epoch_count == routing.selection_count
                    && self.info.waste_count
                        == routing
                            .tools
                            .iter()
                            .map(|tool| tool.waste_deposition_segments)
                            .sum::<u32>() => {}
            _ => return Err(corrupt("replay routing disagrees with bundle record")),
        }
        Ok(())
    }
}
fn corrupt(message: &str) -> ManufacturingError {
    ManufacturingError::new(ManufacturingErrorCode::CorruptArtifact, message)
}
fn u16_at(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap())
}
fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}
fn f64_at(bytes: &[u8], offset: usize) -> f64 {
    f64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

/// Validate one bounded immutable artifact without allocating event objects.
/// Model, support, interface and separator deposition records.
/// Kinds that deposit material, including non-model waste and adhesion (15):
/// the same set the flags rule marks as depositions, so an arc command on any
/// of them may replay as several records sharing its line.
fn deposits(kind: u8) -> bool {
    matches!(kind, 1..=5 | 8..=10 | 13 | 15)
}

pub fn validate_replay_display(
    bytes: &[u8],
    descriptor: &ReplayDisplayDescriptor,
) -> Result<(), ManufacturingError> {
    validate_replay_reader(std::io::Cursor::new(bytes), descriptor)
}

/// Admit exact bytes with a fixed record scratch buffer, retaining sequence state
/// across all index pages. Page boundaries cannot reset tool, E, debt or layers.
pub fn validate_replay_reader(
    mut reader: impl std::io::Read + std::io::Seek,
    descriptor: &ReplayDisplayDescriptor,
) -> Result<(), ManufacturingError> {
    descriptor.validate()?;
    let info = &descriptor.info;
    let mut hasher = Sha256::new();
    let mut header = [0; REPLAY_HEADER_BYTES];
    reader
        .read_exact(&mut header)
        .map_err(|_| corrupt("truncated replay header"))?;
    hasher.update(header);
    let bytes = &header[..];
    if &bytes[..4] != b"SPLR"
        || u16_at(bytes, 4) != REPLAY_SCHEMA_VERSION as u16
        || u16_at(bytes, 6) != 96
        || u32_at(bytes, 8) != info.event_count
        || u32_at(bytes, 12) != REPLAY_RECORD_BYTES as u32
        || u32_at(bytes, 16) != info.deposition_count
        || u32_at(bytes, 20) != info.travel_count
        || u32_at(bytes, 24) != info.layer_count
        || u32_at(bytes, 28) != info.lifecycle_count
        || bytes[80..88].iter().any(|b| *b != 0)
        || u32_at(bytes, 88) != info.process_count
        || u32_at(bytes, 92) != info.tool_epoch_count
    {
        return Err(corrupt("replay header mismatch"));
    }
    for axis in 0..3 {
        if f64_at(bytes, 32 + 8 * axis) != info.bounds_mm.min[axis]
            || f64_at(bytes, 56 + 8 * axis) != info.bounds_mm.max[axis]
        {
            return Err(corrupt("replay header bounds mismatch"));
        }
    }
    let mut previous = [0i32; 3];
    let mut previous_e = 0i64;
    let mut previous_line = 0;
    let mut previous_deposits = false;
    let mut layer = 0;
    let mut layer_deposition = false;
    let mut depositions = 0;
    let mut travels = 0;
    let mut lifecycle = 0;
    let mut lifecycle_phase = 0;
    let mut process = 0;
    let mut retracted_e: Option<i64> = None;
    let dual = info.tool_epoch_count != 0;
    let mut active_tool = 0usize;
    let mut debt = [0i64; 2];
    let mut epochs = 0u32;
    let mut waste = 0u32;
    let mut epoch_waste = false;
    let mut epoch_model = false;
    let mut layer_waste = [false; 2];
    let mut layer_model = false;
    let mut min_um = [i32::MAX; 3];
    let mut max_um = [i32::MIN; 3];
    let mut page_hasher = Sha256::new();
    let mut page_number = 0usize;
    for index in 0..info.event_count as usize {
        let mut record_bytes = [0; REPLAY_RECORD_BYTES];
        reader
            .read_exact(&mut record_bytes)
            .map_err(|_| corrupt("truncated replay record"))?;
        hasher.update(record_bytes);
        page_hasher.update(record_bytes);
        let page = &descriptor.pages[page_number];
        if index as u64 + 1 == page.first_event + u64::from(page.event_count) {
            let hash = SourceHash::from_digest(&page_hasher.finalize_reset().into());
            if hash != page.hash {
                return Err(corrupt("replay page checksum mismatch"));
            }
            page_number += 1;
        }
        let rec = ReplayRecord::decode(&record_bytes);
        let position = rec.position_um;
        let e = rec.e_e8;
        let feed_dmm = rec.feed_dmm;
        let line = rec.line;
        let next_layer = rec.layer;
        let kind = rec.kind;
        let flags = rec.flags;
        let tool = u32::from(rec.tool);
        if (e < 0
            && kind != 11
            && if dual {
                debt[active_tool] == 0
            } else {
                retracted_e.is_none()
            })
            || if kind == 14 {
                feed_dmm != 0
            } else {
                feed_dmm == 0
            }
            // One arc command replays as its planned edges: consecutive
            // depositions may share its line. Lines never go back.
            || line < previous_line
            || (line == previous_line && !(previous_deposits && deposits(kind)))
            || line > MAX_MANUFACTURING_PROGRAM_BYTES
            || (!(6..8).contains(&kind) && next_layer >= info.layer_count)
            || kind > 15
            || flags
                != (u8::from(index != 0 && kind != 14)
                    | if matches!(kind, 1..=5 | 8..=10 | 13 | 15) {
                        2
                    } else {
                        0
                    })
            || (dual && (tool > 1 || (kind != 14 && tool as usize != active_tool)))
            || (!dual && (tool != 0 || kind == 14))
            || (index == 0
                && if dual {
                    kind != 14
                } else {
                    kind != 0 && kind != 6
                })
            || (index == 0 && kind == 0 && next_layer != 0)
        {
            return Err(corrupt("invalid replay record fields"));
        }
        let owner = rec.owner;
        if kind == 15 && owner != u32::MAX {
            return Err(corrupt("waste cannot claim model ownership"));
        }
        if flags & 2 != 0 {
            if rec.width_nm == 0
                || rec.phys_z_lo_delta_nm >= rec.phys_z_hi_delta_nm
                || rec.phys_z_hi_delta_nm.unsigned_abs() > REPLAY_MAX_UPPER_Z_DELTA_NM as u32
                || (owner < u32::MAX - 2 && owner as usize >= MAX_PROCESS_REGIONS)
            {
                return Err(corrupt("invalid nominal deposition association"));
            }
        } else if rec.width_nm != 0
            || rec.phys_z_lo_delta_nm != 0
            || rec.phys_z_hi_delta_nm != 0
            || owner != u32::MAX
        {
            return Err(corrupt("nondeposition has an association"));
        }
        if dual {
            if kind != 6 && next_layer != layer {
                if next_layer != layer + 1
                    || layer_waste != [true; 2]
                    || !layer_model
                    || !matches!(kind, 0 | 11 | 14)
                {
                    return Err(corrupt("incomplete fixed-dual service layer"));
                }
                layer = next_layer;
                layer_waste = [false; 2];
                layer_model = false;
                layer_deposition = false;
            }
            if kind == 14 {
                if lifecycle != 0
                    || epochs >= info.tool_epoch_count
                    || (epochs == 0 && (tool != 0 || next_layer != 0))
                    || (epochs != 0 && tool as usize == active_tool)
                    || layer_waste[tool as usize]
                    || e != 0
                    || (epochs != 0 && (!epoch_waste || debt[active_tool] <= 0))
                {
                    return Err(corrupt("invalid fixed-dual tool epoch"));
                }
                active_tool = tool as usize;
                layer = next_layer;
                epochs += 1;
                epoch_waste = false;
                epoch_model = false;
                layer_deposition = false;
            } else if kind == 6 {
                if next_layer != REPLAY_LIFECYCLE_LAYER
                    || lifecycle >= 2
                    || depositions != info.deposition_count
                    || travels != info.travel_count
                    || epochs != info.tool_epoch_count
                    || !epoch_waste
                    || debt.iter().any(|value| *value <= 0)
                    || e != previous_e
                    || (lifecycle == 0
                        && (position[0] != previous[0]
                            || position[1] != previous[1]
                            || position[2] <= previous[2]))
                    || (lifecycle == 1 && position[2] != previous[2])
                {
                    return Err(corrupt("invalid fixed-dual final lift/park"));
                }
                lifecycle += 1;
            } else {
                if lifecycle != 0
                    || epochs == 0
                    || kind == 7
                    || next_layer < layer
                    || next_layer > layer + 1
                {
                    return Err(corrupt("motion outside fixed-dual tool epoch"));
                }
                match kind {
                    0 => {
                        if e != previous_e {
                            return Err(corrupt("travel changes extrusion"));
                        }
                        travels += 1;
                    }
                    11 => {
                        if position != previous
                            || e >= previous_e
                            || debt[active_tool] != 0
                            || !epoch_waste
                        {
                            return Err(corrupt("invalid fixed-dual retraction"));
                        }
                        debt[active_tool] = previous_e
                            .checked_sub(e)
                            .ok_or_else(|| corrupt("fixed-dual retraction overflow"))?;
                        process += 1;
                    }
                    12 => {
                        if position != previous
                            || e <= previous_e
                            || debt[active_tool] <= 0
                            || e.checked_sub(previous_e) != Some(debt[active_tool])
                            || epoch_waste
                            || epoch_model
                        {
                            return Err(corrupt("invalid fixed-dual recovery"));
                        }
                        debt[active_tool] = 0;
                        process += 1;
                    }
                    _ => {
                        if next_layer != layer
                            || e <= previous_e
                            || position == previous
                            || debt[active_tool] != 0
                            || (kind == 15 && layer_waste[active_tool])
                            || (kind != 15 && !layer_waste[active_tool])
                            || matches!(kind, 9 | 10 | 13)
                        {
                            return Err(corrupt("invalid fixed-dual model or waste deposition"));
                        }
                        if kind == 15 {
                            waste += 1;
                            epoch_waste = true;
                            epoch_model = false;
                            layer_waste[active_tool] = true;
                        } else {
                            epoch_model = true;
                            layer_model = true;
                        }
                        depositions += 1;
                        layer_deposition = true;
                    }
                }
            }
        } else if kind == 6 || kind == 7 {
            if info.lifecycle_count != 4 || next_layer != REPLAY_LIFECYCLE_LAYER {
                return Err(corrupt("invalid lifecycle replay attribution"));
            }
            let required_kind = if lifecycle_phase == 1 { 7 } else { 6 };
            if kind != required_kind
                || lifecycle_phase >= 4
                || (lifecycle_phase < 2 && depositions != 0)
                || (lifecycle_phase >= 2
                    && (depositions != info.deposition_count || travels != info.travel_count))
                || retracted_e.is_some()
            {
                return Err(corrupt("invalid lifecycle replay sequence"));
            }
            if (lifecycle_phase == 2
                && (position[0] != previous[0]
                    || position[1] != previous[1]
                    || position[2] <= previous[2]))
                || (lifecycle_phase == 3 && position[2] != previous[2])
            {
                return Err(corrupt("invalid final lift/park replay"));
            }
            if kind == 7 {
                if index == 0 || e <= previous_e || position == previous {
                    return Err(corrupt("invalid priming replay"));
                }
            } else if e != previous_e {
                return Err(corrupt("lifecycle travel changes extrusion"));
            }
            lifecycle += 1;
            lifecycle_phase += 1;
        } else {
            if info.lifecycle_count == 4 && lifecycle_phase != 2 {
                return Err(corrupt("plan motion outside lifecycle body"));
            }
            let startup_retraction = kind == 11
                && process == 0
                && info.lifecycle_count == 4
                && lifecycle_phase == 2
                && index > 0;
            if depositions == 0
                && travels == 0
                && ((!startup_retraction && kind != 0) || next_layer != 0)
            {
                return Err(corrupt(
                    "body must start with layer-zero travel or complete-job retraction",
                ));
            }
            if next_layer != layer {
                if next_layer <= layer
                    || (travels != 0 && !layer_deposition)
                    || (kind != 0 && kind != 11)
                {
                    return Err(corrupt("invalid replay layer sequence"));
                }
                layer = next_layer;
                layer_deposition = false;
            }
            if kind == 0 {
                if e != previous_e {
                    return Err(corrupt("travel changes extrusion"));
                }
                travels += 1;
            } else if kind == 11 || kind == 12 {
                let wipe_ok = kind == 11
                    && previous_deposits
                    && !startup_retraction
                    && position[2] == previous[2];
                if index == 0 || (position != previous && !wipe_ok) {
                    return Err(corrupt("process extrusion must be known and stationary"));
                }
                if kind == 11 {
                    if retracted_e.is_some() || e >= previous_e {
                        return Err(corrupt("invalid replay retraction"));
                    }
                    retracted_e = Some(previous_e);
                } else {
                    if e <= previous_e || retracted_e != Some(e) {
                        return Err(corrupt("invalid replay recovery"));
                    }
                    retracted_e = None;
                }
                process += 1;
            } else {
                if index == 0 || e <= previous_e || position == previous || retracted_e.is_some() {
                    return Err(corrupt("invalid replay deposition"));
                }
                depositions += 1;
                layer_deposition = true;
            }
        }
        for axis in 0..3 {
            min_um[axis] = min_um[axis].min(position[axis]);
            max_um[axis] = max_um[axis].max(position[axis]);
        }
        previous = position;
        previous_e = e;
        previous_line = line;
        previous_deposits = deposits(kind);
    }
    let min = [
        f64::from(min_um[0]) / 1_000.0,
        f64::from(min_um[1]) / 1_000.0,
        f64::from(min_um[2]) / 1_000.0,
    ];
    let max = [
        f64::from(max_um[0]) / 1_000.0,
        f64::from(max_um[1]) / 1_000.0,
        f64::from(max_um[2]) / 1_000.0,
    ];
    let mut trailing = [0];
    if reader
        .read(&mut trailing)
        .map_err(|_| corrupt("replay read failed"))?
        != 0
        || SourceHash::from_digest(&hasher.finalize().into()).as_str() != descriptor.resource.sha256
    {
        return Err(corrupt("replay bytes size or hash mismatch"));
    }
    reader
        .rewind()
        .map_err(|_| corrupt("replay rewind failed"))?;
    if index_replay(&mut reader, info)? != descriptor.pages {
        return Err(corrupt("replay index metadata mismatch"));
    }
    if !layer_deposition
        || layer + 1 != info.layer_count
        || depositions != info.deposition_count
        || travels != info.travel_count
        || lifecycle != info.lifecycle_count
        || process != info.process_count
        || retracted_e.is_some()
        || (dual
            && (epochs != info.tool_epoch_count
                || waste != info.waste_count
                || process != info.tool_epoch_count * 2 - 2
                || layer_waste != [true; 2]
                || !layer_model
                || !epoch_waste
                || debt.iter().any(|value| *value <= 0)))
        || min != info.bounds_mm.min
        || max != info.bounds_mm.max
    {
        return Err(corrupt("replay aggregate counts or bounds mismatch"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(clippy::too_many_arguments)]
    fn make_record(
        position_mm: [f64; 3],
        e_mm: f64,
        feed_mm_min: f64,
        line: u32,
        tool: u16,
        index: usize,
        kind: u8,
        layer: u32,
        height_nm: i32,
    ) -> [u8; REPLAY_RECORD_BYTES] {
        let associated = matches!(kind, 1..=5 | 8..=10 | 13 | 15);
        ReplayRecord {
            position_um: [
                (position_mm[0] * 1_000.0).round() as i32,
                (position_mm[1] * 1_000.0).round() as i32,
                (position_mm[2] * 1_000.0).round() as i32,
            ],
            e_e8: (e_mm * REPLAY_E_TICKS_PER_MM as f64).round() as i64,
            feed_dmm: (feed_mm_min * 10.0).round() as u32,
            line,
            tool,
            kind,
            flags: u8::from(index != 0 && kind != 14) | if associated { 2 } else { 0 },
            width_nm: if associated { 450_000 } else { 0 },
            phys_z_lo_delta_nm: if associated { -height_nm } else { 0 },
            phys_z_hi_delta_nm: 0,
            owner: u32::MAX,
            layer,
        }
        .encode()
    }

    fn encoded() -> (Vec<u8>, ReplayDisplayDescriptor) {
        let mut bytes = vec![0; REPLAY_HEADER_BYTES];
        bytes[..4].copy_from_slice(b"SPLR");
        bytes[4..6].copy_from_slice(&(REPLAY_SCHEMA_VERSION as u16).to_le_bytes());
        bytes[6..8].copy_from_slice(&96u16.to_le_bytes());
        for (offset, value) in [
            (8, 4u32),
            (12, REPLAY_RECORD_BYTES as u32),
            (16, 2),
            (20, 2),
            (24, 1),
        ] {
            bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        for axis in 0..3 {
            bytes[56 + axis * 8..64 + axis * 8].copy_from_slice(&1.0f64.to_le_bytes());
        }
        // Unknown first endpoint, deposition, known coincident travel, deposition.
        for (index, (position, e, kind)) in [
            ([0.0f64; 3], 0.0f64, 0u8),
            ([1.0; 3], 1.0, 1),
            ([1.0; 3], 1.0, 0),
            ([0.0; 3], 2.0, 2),
        ]
        .into_iter()
        .enumerate()
        {
            bytes.extend_from_slice(&make_record(
                position,
                e,
                600.0,
                index as u32 + 5,
                0,
                index,
                kind,
                0,
                200_000,
            ));
        }
        let hash = SourceHash::from_bytes(&bytes);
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
            resource: ArtifactView {
                name: format!("artifacts/{}", hash.as_str()),
                sha256: hash.as_str().into(),
                size_bytes: bytes.len().to_string(),
                media_type: REPLAY_MEDIA_TYPE.into(),
            },
        };
        descriptor.pages = index_replay(std::io::Cursor::new(&bytes), &descriptor.info).unwrap();
        (bytes, descriptor)
    }
    #[test]
    fn arc_edges_may_share_a_line_only_between_depositions() {
        // Records: position, E, kind, source line.
        let build = |records: &[([f64; 3], f64, u8, u32)]| {
            let mut bytes = vec![0; REPLAY_HEADER_BYTES];
            bytes[..4].copy_from_slice(b"SPLR");
            bytes[4..6].copy_from_slice(&(REPLAY_SCHEMA_VERSION as u16).to_le_bytes());
            bytes[6..8].copy_from_slice(&96u16.to_le_bytes());
            let depositions = records.iter().filter(|r| r.2 != 0).count() as u32;
            let travels = records.len() as u32 - depositions;
            for (offset, value) in [
                (8, records.len() as u32),
                (12, REPLAY_RECORD_BYTES as u32),
                (16, depositions),
                (20, travels),
                (24, 1),
            ] {
                bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            }
            for axis in 0..3 {
                bytes[56 + axis * 8..64 + axis * 8].copy_from_slice(&1.0f64.to_le_bytes());
            }
            for (index, (position, e, kind, line)) in records.iter().enumerate() {
                bytes.extend_from_slice(&make_record(
                    *position, *e, 600.0, *line, 0, index, *kind, 0, 200_000,
                ));
            }
            let (_, mut descriptor) = encoded();
            descriptor.info.event_count = records.len() as u32;
            descriptor.info.deposition_count = depositions;
            descriptor.info.travel_count = travels;
            descriptor.resource.size_bytes = bytes.len().to_string();
            rebind(&bytes, &mut descriptor);
            validate_replay_display(&bytes, &descriptor)
        };
        let start = ([0.0; 3], 0.0, 0, 5);
        // One arc command replayed as two planned edges.
        build(&[start, ([1.0; 3], 1.0, 1, 6), ([1.0, 0.0, 1.0], 2.0, 1, 6)]).unwrap();
        // Lines never go back, and a travel never shares a deposition's line.
        assert!(build(&[start, ([1.0; 3], 1.0, 1, 6), ([1.0, 0.0, 1.0], 2.0, 1, 5)]).is_err());
        assert!(build(&[start, ([1.0; 3], 1.0, 1, 6), ([0.0; 3], 1.0, 0, 6)]).is_err());
        assert!(build(&[([0.0; 3], 0.0, 0, 6), ([1.0; 3], 1.0, 1, 6)]).is_err());
    }
    #[test]
    fn fixed_dual_epochs_break_frames_and_keep_waste_explicit() {
        let (body, mut descriptor) = encoded();
        let mut bytes = body[..REPLAY_HEADER_BYTES].to_vec();
        let events = [
            ([0.0, 0.0, 0.0], 0.0, 14, 0),
            ([0.0, 0.0, 1.0], 0.0, 0, 0),
            ([1.0, 0.0, 1.0], 1.0, 15, 0),
            ([1.0, 1.0, 1.0], 1.0, 0, 0),
            ([0.0, 1.0, 1.0], 2.0, 1, 0),
            ([0.0, 1.0, 1.0], 1.5, 11, 0),
            ([0.0, 1.0, 2.0], 1.5, 0, 0),
            ([2.0, 1.0, 2.0], 0.0, 14, 1),
            ([2.0, 0.0, 1.0], 0.0, 0, 1),
            ([3.0, 0.0, 1.0], 1.0, 15, 1),
            ([3.0, 1.0, 1.0], 1.0, 0, 1),
            ([2.0, 1.0, 1.0], 2.0, 2, 1),
            ([2.0, 1.0, 1.0], 1.5, 11, 1),
            ([2.0, 1.0, 3.0], 1.5, 6, 1),
            ([3.0, 1.0, 3.0], 1.5, 6, 1),
        ];
        for (index, (position, e, kind, tool)) in events.into_iter().enumerate() {
            let feed = if kind == 14 { 0.0 } else { 600.0 };
            let layer = if kind == 6 { REPLAY_LIFECYCLE_LAYER } else { 0 };
            bytes.extend_from_slice(&make_record(
                position,
                e,
                feed,
                index as u32 + 1,
                tool,
                index,
                kind,
                layer,
                200_000,
            ));
        }
        for (offset, value) in [(8, 15u32), (16, 4), (20, 5), (28, 2), (88, 2), (92, 2)] {
            bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        let bounds = AabbMm::new([0.0; 3], [3.0, 1.0, 3.0]).unwrap();
        for axis in 0..3 {
            bytes[56 + axis * 8..64 + axis * 8].copy_from_slice(&bounds.max[axis].to_le_bytes());
        }
        descriptor.info.event_count = 15;
        descriptor.info.deposition_count = 4;
        descriptor.info.travel_count = 5;
        descriptor.info.lifecycle_count = 2;
        descriptor.info.process_count = 2;
        descriptor.info.tool_epoch_count = 2;
        descriptor.info.waste_count = 2;
        descriptor.info.bounds_mm = bounds;
        descriptor.resource.size_bytes = bytes.len().to_string();
        rebind(&bytes, &mut descriptor);
        validate_replay_display(&bytes, &descriptor).unwrap();
        for (record, offset, value) in [
            (0, REPLAY_FLAGS_OFFSET, 1u32),
            (1, REPLAY_TOOL_OFFSET, 1),
            (2, REPLAY_OWNER_OFFSET, 0),
            (7, REPLAY_TOOL_OFFSET, 0),
            (7, REPLAY_FLAGS_OFFSET, 1),
            (9, REPLAY_KIND_OFFSET, 1),
            (12, REPLAY_KIND_OFFSET, 0),
        ] {
            let mut bad = bytes.clone();
            let start = REPLAY_HEADER_BYTES + record * REPLAY_RECORD_BYTES + offset;
            if offset == REPLAY_OWNER_OFFSET {
                bad[start..start + 4].copy_from_slice(&value.to_le_bytes());
            } else {
                bad[start] = value as u8;
            }
            let mut rebound = descriptor.clone();
            rebind(&bad, &mut rebound);
            assert!(
                validate_replay_display(&bad, &rebound).is_err(),
                "record {record}, offset {offset}"
            );
        }
        let mut old = bytes.clone();
        old[4..6].copy_from_slice(&7u16.to_le_bytes());
        rebind(&old, &mut descriptor);
        assert!(validate_replay_display(&old, &descriptor).is_err());
    }
    #[test]
    fn layers_beyond_the_former_u16_index_are_admitted_and_indexed() {
        // 70,000 layers: well past the 65,534 layers the old u16 record held.
        const LAYERS: u32 = 70_000;
        let (body, mut descriptor) = encoded();
        let mut bytes = body[..REPLAY_HEADER_BYTES].to_vec();
        let mut e = 0.0f64;
        let height = 0.01f64;
        for layer in 0..LAYERS {
            let z = f64::from(layer + 1) * height;
            for (offset, kind) in [(0usize, 0u8), (1, 1)] {
                let index = (layer * 2) as usize + offset;
                let position = [offset as f64, 0.0, z];
                if kind == 1 {
                    e += 1.0;
                }
                bytes.extend_from_slice(&make_record(
                    position,
                    e,
                    600.0,
                    index as u32 + 1,
                    0,
                    index,
                    kind,
                    layer,
                    10_000,
                ));
            }
        }
        let top = f64::from(LAYERS) * height;
        for (offset, value) in [(8, 2 * LAYERS), (16, LAYERS), (20, LAYERS), (24, LAYERS)] {
            bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        let bounds = AabbMm::new([0.0, 0.0, height], [1.0, 0.0, top]).unwrap();
        for axis in 0..3 {
            bytes[32 + axis * 8..40 + axis * 8].copy_from_slice(&bounds.min[axis].to_le_bytes());
            bytes[56 + axis * 8..64 + axis * 8].copy_from_slice(&bounds.max[axis].to_le_bytes());
        }
        descriptor.info.event_count = 2 * LAYERS;
        descriptor.info.deposition_count = LAYERS;
        descriptor.info.travel_count = LAYERS;
        descriptor.info.layer_count = LAYERS;
        descriptor.info.bounds_mm = bounds;
        descriptor.resource.size_bytes = bytes.len().to_string();
        rebind(&bytes, &mut descriptor);
        validate_replay_display(&bytes, &descriptor).unwrap();
        let last = descriptor.pages.last().unwrap();
        assert_eq!(last.last_layer, LAYERS - 1);
        assert!(descriptor.pages.len() > 1);
        let records = bytes[REPLAY_HEADER_BYTES..]
            .as_chunks::<REPLAY_RECORD_BYTES>()
            .0;
        assert_eq!(replay_record_layer(&records[records.len() - 1]), LAYERS - 1);
        // A layer index past the declared count is still refused.
        let mut beyond = bytes.clone();
        let start = REPLAY_HEADER_BYTES + (2 * LAYERS as usize - 1) * REPLAY_RECORD_BYTES;
        beyond[start + REPLAY_LAYER_OFFSET..start + REPLAY_LAYER_OFFSET + 4]
            .copy_from_slice(&LAYERS.to_le_bytes());
        let mut rebound = descriptor.clone();
        rebind(&beyond, &mut rebound);
        assert!(validate_replay_display(&beyond, &rebound).is_err());
    }
    #[test]
    fn nominal_associations_require_deposition_and_bounded_finite_dimensions() {
        let (bytes, descriptor) = encoded();
        for (record, offset, value) in [
            (0, 32usize, 1_000_000u32.to_le_bytes()),
            (1, 32, 0u32.to_le_bytes()),
            (1, 36, 0i32.to_le_bytes()),
            (1, 40, 501i32.to_le_bytes()),
        ] {
            let mut bad = bytes.clone();
            let start = REPLAY_HEADER_BYTES + record * REPLAY_RECORD_BYTES + offset;
            bad[start..start + 4].copy_from_slice(&value);
            let mut rebound = descriptor.clone();
            rebind(&bad, &mut rebound);
            assert!(validate_replay_display(&bad, &rebound).is_err());
        }
        for (record, owner) in [(0, 0), (1, MAX_PROCESS_REGIONS as u32)] {
            let mut bad = bytes.clone();
            let start = REPLAY_HEADER_BYTES + record * REPLAY_RECORD_BYTES + REPLAY_OWNER_OFFSET;
            bad[start..start + 4].copy_from_slice(&owner.to_le_bytes());
            let mut rebound = descriptor.clone();
            rebind(&bad, &mut rebound);
            assert!(validate_replay_display(&bad, &rebound).is_err());
        }
    }
    fn rebind(bytes: &[u8], descriptor: &mut ReplayDisplayDescriptor) {
        let hash = SourceHash::from_bytes(bytes);
        descriptor.resource.name = format!("artifacts/{}", hash.as_str());
        descriptor.resource.sha256 = hash.as_str().into();
        if let Ok(pages) = index_replay(std::io::Cursor::new(bytes), &descriptor.info) {
            descriptor.pages = pages;
        }
    }
    #[test]
    fn complete_body_startup_retraction_uses_known_prime_endpoint() {
        let (body, mut descriptor) = encoded();
        let mut bytes = body[..96].to_vec();
        let records = [
            ([0.0f64; 3], 0.0f64, 6u8, REPLAY_LIFECYCLE_LAYER),
            ([0.0, 1.0, 0.0], 1.0, 7, REPLAY_LIFECYCLE_LAYER),
            ([0.0, 1.0, 0.0], 0.2, 11, 0),
            ([0.0; 3], 0.2, 0, 0),
            ([0.0; 3], 1.0, 12, 0),
            ([1.0; 3], 2.0, 1, 0),
            ([1.0; 3], 2.0, 0, 0),
            ([0.0; 3], 3.0, 2, 0),
            ([0.0, 0.0, 2.0], 3.0, 6, REPLAY_LIFECYCLE_LAYER),
            ([1.0, 0.0, 2.0], 3.0, 6, REPLAY_LIFECYCLE_LAYER),
        ];
        for (index, (position, e, kind, layer)) in records.into_iter().enumerate() {
            bytes.extend_from_slice(&make_record(
                position,
                e,
                600.0,
                index as u32 + 1,
                0,
                index,
                kind,
                layer,
                200_000,
            ));
        }
        for (offset, value) in [(8, 10u32), (28, 4), (88, 2)] {
            bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        bytes[72..80].copy_from_slice(&2.0f64.to_le_bytes());
        descriptor.info.event_count = 10;
        descriptor.info.lifecycle_count = 4;
        descriptor.info.process_count = 2;
        descriptor.info.bounds_mm.max[2] = 2.0;
        descriptor.resource.size_bytes = bytes.len().to_string();
        rebind(&bytes, &mut descriptor);
        validate_replay_display(&bytes, &descriptor).unwrap();
        let rec2 = REPLAY_HEADER_BYTES + 2 * REPLAY_RECORD_BYTES;
        let rec4 = REPLAY_HEADER_BYTES + 4 * REPLAY_RECORD_BYTES;
        for (offset, value) in [
            (rec2 + REPLAY_FLAGS_OFFSET, 0u8),
            (rec2 + REPLAY_LAYER_OFFSET, 1),
            (rec2 + REPLAY_KIND_OFFSET, 12),
        ] {
            let mut bad = bytes.clone();
            bad[offset] = value;
            let mut rebound = descriptor.clone();
            rebind(&bad, &mut rebound);
            assert!(validate_replay_display(&bad, &rebound).is_err());
        }
        {
            let mut bad = bytes.clone();
            bad[rec2..rec2 + 4].copy_from_slice(&100i32.to_le_bytes());
            let mut rebound = descriptor.clone();
            rebind(&bad, &mut rebound);
            assert!(validate_replay_display(&bad, &rebound).is_err());
        }
        {
            let mut bad = bytes.clone();
            bad[rec4 + 12..rec4 + 20].copy_from_slice(&(110_000_000i64).to_le_bytes());
            let mut rebound = descriptor.clone();
            rebind(&bad, &mut rebound);
            assert!(validate_replay_display(&bad, &rebound).is_err());
        }
    }
    #[test]
    fn stationary_process_roles_and_exact_recovery_are_checked() {
        let (mut bytes, mut descriptor) = encoded();
        let rec0_end = REPLAY_HEADER_BYTES + REPLAY_RECORD_BYTES;
        let mut events = Vec::with_capacity(bytes.len() + 2 * REPLAY_RECORD_BYTES);
        events.extend_from_slice(&bytes[..rec0_end]);
        for (e_e8, kind, line) in [(-80_000_000i64, 11u8, 6u32), (0, 12, 7)] {
            let mut record = bytes[REPLAY_HEADER_BYTES..rec0_end].to_vec();
            record[12..20].copy_from_slice(&e_e8.to_le_bytes());
            record[REPLAY_LINE_OFFSET..REPLAY_LINE_OFFSET + 4].copy_from_slice(&line.to_le_bytes());
            record[REPLAY_KIND_OFFSET] = kind;
            record[REPLAY_FLAGS_OFFSET] = 1;
            events.extend_from_slice(&record);
        }
        for record in bytes[rec0_end..].as_chunks_mut::<REPLAY_RECORD_BYTES>().0 {
            let line = u32_at(record, REPLAY_LINE_OFFSET) + 2;
            record[REPLAY_LINE_OFFSET..REPLAY_LINE_OFFSET + 4].copy_from_slice(&line.to_le_bytes());
        }
        events.extend_from_slice(&bytes[rec0_end..]);
        events[8..12].copy_from_slice(&6u32.to_le_bytes());
        events[88..92].copy_from_slice(&2u32.to_le_bytes());
        descriptor.info.event_count = 6;
        descriptor.info.process_count = 2;
        descriptor.resource.size_bytes = events.len().to_string();
        rebind(&events, &mut descriptor);
        validate_replay_display(&events, &descriptor).unwrap();
        let rec1 = REPLAY_HEADER_BYTES + REPLAY_RECORD_BYTES;
        let rec2 = REPLAY_HEADER_BYTES + 2 * REPLAY_RECORD_BYTES;
        let rec3 = REPLAY_HEADER_BYTES + 3 * REPLAY_RECORD_BYTES;
        {
            let mut corrupted = events.clone();
            corrupted[rec1..rec1 + 4].copy_from_slice(&100i32.to_le_bytes());
            let mut rebound = descriptor.clone();
            rebind(&corrupted, &mut rebound);
            assert!(validate_replay_display(&corrupted, &rebound).is_err());
        }
        for (offset, e_e8) in [(rec1 + 12, 0i64), (rec2 + 12, 10_000_000i64)] {
            let mut corrupted = events.clone();
            corrupted[offset..offset + 8].copy_from_slice(&e_e8.to_le_bytes());
            let mut rebound = descriptor.clone();
            rebind(&corrupted, &mut rebound);
            assert!(validate_replay_display(&corrupted, &rebound).is_err());
        }
        for kind in [8, 9, 10, 13] {
            let mut role = events.clone();
            role[rec3 + REPLAY_KIND_OFFSET] = kind;
            let mut rebound = descriptor.clone();
            rebind(&role, &mut rebound);
            validate_replay_display(&role, &rebound).unwrap();
        }
    }
    #[test]
    fn packed_admission_checks_semantics_even_with_rehashed_corruption() {
        let (bytes, descriptor) = encoded();
        validate_replay_display(&bytes, &descriptor).unwrap();
        let r0 = REPLAY_HEADER_BYTES;
        let r1 = REPLAY_HEADER_BYTES + REPLAY_RECORD_BYTES;
        let r2 = REPLAY_HEADER_BYTES + 2 * REPLAY_RECORD_BYTES;
        for (offset, value) in [
            (28, 1),
            (80, 1),
            (r0 + REPLAY_FLAGS_OFFSET, 1),
            (r1 + REPLAY_FLAGS_OFFSET, 0),
            (r0 + REPLAY_KIND_OFFSET, 1),
            (r2 + REPLAY_KIND_OFFSET, 3),
            (r2 + REPLAY_LAYER_OFFSET, 1),
            (r1 + REPLAY_KIND_OFFSET, 14),
        ] {
            let mut corrupted = bytes.clone();
            corrupted[offset] = value;
            let mut rebound = descriptor.clone();
            rebind(&corrupted, &mut rebound);
            assert!(
                validate_replay_display(&corrupted, &rebound).is_err(),
                "offset {offset}"
            );
        }
        // Zero feed on travel record 0.
        {
            let mut corrupted = bytes.clone();
            corrupted[r0 + 20..r0 + 24].copy_from_slice(&0u32.to_le_bytes());
            let mut rebound = descriptor.clone();
            rebind(&corrupted, &mut rebound);
            assert!(validate_replay_display(&corrupted, &rebound).is_err());
        }
        // Extrusion change on travel (r2) and zero extrusion on deposition (r1).
        for (offset, e_e8) in [(r2 + 12, 150_000_000i64), (r1 + 12, 0i64)] {
            let mut corrupted = bytes.clone();
            corrupted[offset..offset + 8].copy_from_slice(&e_e8.to_le_bytes());
            let mut rebound = descriptor.clone();
            rebind(&corrupted, &mut rebound);
            assert!(validate_replay_display(&corrupted, &rebound).is_err());
        }
        // Old schema versions (including SPLR v7) are refused.
        for old_rev in [3u16, 7u16] {
            let mut old = bytes.clone();
            old[4..6].copy_from_slice(&old_rev.to_le_bytes());
            let mut old_descriptor = descriptor.clone();
            rebind(&old, &mut old_descriptor);
            assert!(validate_replay_display(&old, &old_descriptor).is_err());
            old_descriptor.info.schema_version = u32::from(old_rev);
            assert!(old_descriptor.validate().is_err());
        }
        let mut corrupted = bytes.clone();
        corrupted[r1 + REPLAY_LINE_OFFSET..r1 + REPLAY_LINE_OFFSET + 4]
            .copy_from_slice(&5u32.to_le_bytes());
        let mut rebound = descriptor.clone();
        rebind(&corrupted, &mut rebound);
        assert!(validate_replay_display(&corrupted, &rebound).is_err());
        let mut wrong_bounds = descriptor.clone();
        wrong_bounds.info.bounds_mm.max[0] = 2.0;
        assert!(validate_replay_display(&bytes, &wrong_bounds).is_err());
        let mut truncated = bytes.clone();
        truncated.pop();
        assert!(validate_replay_display(&truncated, &descriptor).is_err());
    }
    #[test]
    fn a_valid_page_hash_cannot_authorize_forged_visibility_metadata() {
        let (bytes, descriptor) = encoded();
        for field in 0..4 {
            let mut forged = descriptor.clone();
            match field {
                0 => forged.pages[0].bounds_mm.min[0] = 0.25,
                1 => forged.pages[0].physical_z_mm[0] -= 0.1,
                2 => forged.pages[0].first_line += 1,
                _ => forged.pages[0].last_line -= 1,
            }
            forged.validate().unwrap();
            assert!(validate_replay_reader(std::io::Cursor::new(&bytes), &forged).is_err());
        }
        for field in 0..3 {
            let mut forged = descriptor.clone();
            match field {
                0 => forged.pages[0].first_event += 1,
                1 => forged.pages[0].event_count -= 1,
                _ => forged.pages.clear(),
            }
            assert!(forged.validate().is_err());
        }
    }
}
