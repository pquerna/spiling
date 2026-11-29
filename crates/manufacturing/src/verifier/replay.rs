// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0

use spiling_contracts::{
    geometry::AabbMm,
    manufacturing::*,
    units::{CommandUm, FeedDeciMmPerMin, Nm, WidthNm},
};
use std::io::{Read, Write};

/// Layer of the fixed start/end lifecycle moves.
pub(crate) const LIFECYCLE_LAYER: u32 = REPLAY_LIFECYCLE_LAYER;

#[allow(clippy::too_many_arguments)]
fn encode_replay_record(
    position: [f64; 3],
    e: f64,
    feed: f64,
    line: u32,
    layer: u32,
    kind: u8,
    active_tool: u32,
    has_prior_event: bool,
    association: Option<super::expected::Association>,
) -> Result<([u8; REPLAY_RECORD_BYTES], [i32; 3]), ManufacturingError> {
    let to_um = |value: f64, axis: &str| -> Result<i32, ManufacturingError> {
        let um = CommandUm::from_mm(value)
            .map_err(|err| super::failed(format!("replay {axis} coordinate: {err}")))?;
        i32::try_from(um.0)
            .map_err(|_| super::failed(format!("replay {axis} coordinate exceeds i32 um")))
    };
    let pos_um = [
        to_um(position[0], "X")?,
        to_um(position[1], "Y")?,
        to_um(position[2], "Z")?,
    ];
    if !e.is_finite() || (e * REPLAY_E_TICKS_PER_MM as f64).abs() > (1_u64 << 52) as f64 {
        return Err(super::failed(
            "replay extrusion outside exact E8 tick range",
        ));
    }
    let e_e8 = (e * REPLAY_E_TICKS_PER_MM as f64).round() as i64;
    let feed_dmm = FeedDeciMmPerMin::from_mm_per_min(feed)
        .map_err(|err| super::failed(format!("replay feedrate: {err}")))?
        .0;
    let z_nm = i64::from(pos_um[2]) * 1_000;
    let (width_nm, phys_z_lo_delta_nm, phys_z_hi_delta_nm, owner) = match association {
        Some(association) => {
            let owner = match association.owner {
                None => u32::MAX,
                Some(DepositionOwner::MandatorySkin { .. }) => u32::MAX - 1,
                Some(DepositionOwner::Wall) => u32::MAX - 2,
                Some(DepositionOwner::Regional { region_index }) => u32::from(region_index),
                Some(DepositionOwner::RegionalSkinBridge { .. }) => {
                    return Err(super::failed(
                        "mixed ownership must be projected per actual segment",
                    ));
                }
            };
            let width_nm = WidthNm::from_mm(association.width)
                .map_err(|err| super::failed(format!("replay bead width: {err}")))?
                .0;
            let lo_nm = Nm::from_mm(association.physical_z[0])
                .map_err(|err| super::failed(format!("replay lower Z: {err}")))?
                .0;
            let hi_nm = Nm::from_mm(association.physical_z[1])
                .map_err(|err| super::failed(format!("replay upper Z: {err}")))?
                .0;
            let lo_delta = i32::try_from(lo_nm - z_nm)
                .map_err(|_| super::failed("replay lower Z delta exceeds i32"))?;
            let hi_delta = i32::try_from(hi_nm - z_nm)
                .map_err(|_| super::failed("replay upper Z delta exceeds i32"))?;
            (width_nm, lo_delta, hi_delta, owner)
        }
        None => (0, 0, 0, u32::MAX),
    };
    let tool = u16::try_from(active_tool)
        .map_err(|_| super::failed("replay active tool exceeds its u16 field"))?;
    let flags = u8::from(has_prior_event && kind != 14) | if association.is_some() { 2 } else { 0 };
    let record = ReplayRecord {
        position_um: pos_um,
        e_e8,
        feed_dmm,
        line,
        tool,
        kind,
        flags,
        width_nm,
        phys_z_lo_delta_nm,
        phys_z_hi_delta_nm,
        owner,
        layer,
    }
    .encode();
    Ok((record, pos_um))
}

/// Per-group replay record buffer encoded in parallel and merged into
/// [`ReplaySink`] in exact ascending layer order.
pub(super) struct ReplayChunk {
    bytes: Vec<u8>,
    min_um: [i32; 3],
    max_um: [i32; 3],
    events: u32,
    depositions: u32,
    travels: u32,
    process: u32,
    has_prior_event: bool,
}

impl ReplayChunk {
    pub(super) fn new(has_prior_event: bool, reserve_events: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(reserve_events.saturating_mul(REPLAY_RECORD_BYTES)),
            min_um: [i32::MAX; 3],
            max_um: [i32::MIN; 3],
            events: 0,
            depositions: 0,
            travels: 0,
            process: 0,
            has_prior_event,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn push_associated(
        &mut self,
        position: [f64; 3],
        e: f64,
        feed: f64,
        line: u32,
        layer: u32,
        kind: u8,
        association: Option<super::expected::Association>,
    ) -> Result<(), ManufacturingError> {
        let (record, pos_um) = encode_replay_record(
            position,
            e,
            feed,
            line,
            layer,
            kind,
            0,
            self.has_prior_event || self.events != 0,
            association,
        )?;
        self.bytes.extend_from_slice(&record);
        for axis in 0..3 {
            self.min_um[axis] = self.min_um[axis].min(pos_um[axis]);
            self.max_um[axis] = self.max_um[axis].max(pos_um[axis]);
        }
        self.events = self
            .events
            .checked_add(1)
            .ok_or_else(|| super::failed("replay chunk event count overflow"))?;
        if matches!(kind, 11 | 12) {
            self.process += 1;
        } else if kind == 0 {
            self.travels += 1;
        } else {
            self.depositions += 1;
        }
        Ok(())
    }
}

/// Optional bounded byte sink; no per-motion object vector or planner positions.
pub(crate) struct ReplaySink {
    bytes: spiling_chunks::ChunkWriter,
    min_um: [i32; 3],
    max_um: [i32; 3],
    events: u32,
    depositions: u32,
    travels: u32,
    layers: u32,
    lifecycle: u32,
    process: u32,
    epochs: u32,
    active_tool: u32,
    expected_events: u32,
    /// The actual stream outgrew the display budget. Recording stopped and the
    /// buffer was released; independent verification still covers the program.
    omitted: bool,
}
impl ReplaySink {
    pub(crate) fn new(layer_count: usize) -> Result<Self, ManufacturingError> {
        Self::with_capacity(layer_count, MAX_REPLAY_EVENTS as usize)
    }
    /// A sink admitting at most `capacity` display events.
    pub(crate) fn with_capacity(
        layer_count: usize,
        capacity: usize,
    ) -> Result<Self, ManufacturingError> {
        let layers = u32::try_from(layer_count).map_err(|_| {
            ManufacturingError::new(
                ManufacturingErrorCode::ResourceLimit,
                "replay layer count exceeds its u32 representation",
            )
        })?;
        let events = capacity.min(MAX_REPLAY_EVENTS as usize);
        let buffer = spiling_chunks::ChunkWriter::spooled(u64::from(MAX_REPLAY_DISPLAY_BYTES))
            .map_err(|e| super::failed(format!("replay spool: {e}")))?;
        Ok(Self {
            bytes: buffer,
            min_um: [i32::MAX; 3],
            max_um: [i32::MIN; 3],
            events: 0,
            depositions: 0,
            travels: 0,
            layers,
            lifecycle: 0,
            process: 0,
            epochs: 0,
            active_tool: 0,
            expected_events: events as u32,
            omitted: false,
        })
    }
    pub(super) fn set_active_tool(&mut self, tool: u8) {
        self.active_tool = u32::from(tool);
    }
    pub(super) fn push_epoch(
        &mut self,
        position: [f64; 3],
        tool: u8,
        line: u32,
        layer: u32,
    ) -> Result<(), ManufacturingError> {
        self.active_tool = u32::from(tool);
        self.push(position, 0.0, 0.0, line, layer, 14)
    }
    pub(super) fn push(
        &mut self,
        position: [f64; 3],
        e: f64,
        feed: f64,
        line: u32,
        layer: u32,
        kind: u8,
    ) -> Result<(), ManufacturingError> {
        self.push_associated(position, e, feed, line, layer, kind, None)
    }
    #[allow(clippy::too_many_arguments)]
    pub(super) fn push_associated(
        &mut self,
        position: [f64; 3],
        e: f64,
        feed: f64,
        line: u32,
        layer: u32,
        kind: u8,
        association: Option<super::expected::Association>,
    ) -> Result<(), ManufacturingError> {
        if self.omitted {
            return Ok(());
        }
        // Category counts are bounded by the display byte budget below; only
        // the fixed lifecycle has a semantic count.
        if matches!(kind, 6 | 7) && self.lifecycle >= 4 {
            return Err(super::failed("replay lifecycle exceeds its four moves"));
        }
        // SPLR records carry every u32 layer; `u32::MAX` is the lifecycle
        // sentinel and is never a scheduled layer.
        let record_layer = layer;
        if self.events >= self.expected_events {
            // Only an explicitly constrained sink can omit output. Production
            // derives its representation from the admitted command counts.
            self.omitted = true;
            return Ok(());
        }
        let (record, pos_um) = encode_replay_record(
            position,
            e,
            feed,
            line,
            record_layer,
            kind,
            self.active_tool,
            self.events != 0,
            association,
        )?;
        self.bytes
            .write_all(&record)
            .map_err(|e| super::failed(format!("replay spool write: {e}")))?;
        for axis in 0..3 {
            self.min_um[axis] = self.min_um[axis].min(pos_um[axis]);
            self.max_um[axis] = self.max_um[axis].max(pos_um[axis]);
        }
        self.events += 1;
        if matches!(kind, 6 | 7) {
            self.lifecycle += 1;
        } else if matches!(kind, 11 | 12) {
            self.process += 1;
        } else if kind == 14 {
            self.epochs += 1;
        } else if kind == 0 {
            self.travels += 1;
        } else {
            self.depositions += 1;
        }
        Ok(())
    }

    pub(super) fn has_events(&self) -> bool {
        self.events != 0
    }

    pub(super) fn append_chunk(&mut self, chunk: &ReplayChunk) -> Result<(), ManufacturingError> {
        if self.omitted || chunk.events == 0 {
            return Ok(());
        }
        if self
            .events
            .checked_add(chunk.events)
            .is_none_or(|total| total > self.expected_events)
        {
            self.omitted = true;
            return Ok(());
        }
        self.bytes
            .write_all(&chunk.bytes)
            .map_err(|e| super::failed(format!("replay spool write: {e}")))?;
        for axis in 0..3 {
            self.min_um[axis] = self.min_um[axis].min(chunk.min_um[axis]);
            self.max_um[axis] = self.max_um[axis].max(chunk.max_um[axis]);
        }
        self.events += chunk.events;
        self.depositions += chunk.depositions;
        self.travels += chunk.travels;
        self.process += chunk.process;
        Ok(())
    }
    /// True when the actual stream exceeded the display budget.
    pub(crate) fn omitted(&self) -> bool {
        self.omitted
    }
    pub(crate) fn finish(
        self,
    ) -> Result<(spiling_chunks::ChunkSource, AabbMm), ManufacturingError> {
        if self.omitted {
            return Err(ManufacturingError::new(
                ManufacturingErrorCode::ResourceLimit,
                "actual motion exceeds the replay display format (bytes or u16 layer index)",
            ));
        }
        if self.events == 0 || !self.process.is_multiple_of(2) {
            return Err(super::failed("incomplete replay display"));
        }
        let min = [
            f64::from(self.min_um[0]) / 1_000.0,
            f64::from(self.min_um[1]) / 1_000.0,
            f64::from(self.min_um[2]) / 1_000.0,
        ];
        let max = [
            f64::from(self.max_um[0]) / 1_000.0,
            f64::from(self.max_um[1]) / 1_000.0,
            f64::from(self.max_um[2]) / 1_000.0,
        ];
        let mut header = [0; REPLAY_HEADER_BYTES];
        header[..4].copy_from_slice(b"SPLR");
        header[4..6].copy_from_slice(&(REPLAY_SCHEMA_VERSION as u16).to_le_bytes());
        header[6..8].copy_from_slice(&(REPLAY_HEADER_BYTES as u16).to_le_bytes());
        for (offset, value) in [
            (8, self.events),
            (12, REPLAY_RECORD_BYTES as u32),
            (16, self.depositions),
            (20, self.travels),
            (24, self.layers),
            (28, self.lifecycle),
            (88, self.process),
            (92, self.epochs),
        ] {
            header[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        for axis in 0..3 {
            header[32 + 8 * axis..40 + 8 * axis].copy_from_slice(&min[axis].to_le_bytes());
            header[56 + 8 * axis..64 + 8 * axis].copy_from_slice(&max[axis].to_le_bytes());
        }
        let bounds = AabbMm::new(min, max).map_err(|e| super::failed(e.message))?;
        let body = self
            .bytes
            .finish()
            .map_err(|e| super::failed(format!("replay spool seal: {e}")))?;
        let mut stream = std::io::Cursor::new(header).chain(body.reader());
        let mut writer = spiling_chunks::ChunkWriter::spooled(u64::from(MAX_REPLAY_DISPLAY_BYTES))
            .map_err(|e| super::failed(format!("replay spool: {e}")))?;
        std::io::copy(&mut stream, &mut writer)
            .map_err(|e| super::failed(format!("replay spool finish: {e}")))?;
        let bytes = writer
            .finish()
            .map_err(|e| super::failed(format!("replay spool seal: {e}")))?;
        Ok((bytes, bounds))
    }
}
