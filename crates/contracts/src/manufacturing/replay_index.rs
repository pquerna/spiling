// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0

//! Descriptive index over the exact SPLR8 integer-tick command stream, never new motion.
use super::*;
use std::io::Read;
fn corrupt(message: &str) -> ManufacturingError {
    ManufacturingError::new(ManufacturingErrorCode::CorruptArtifact, message)
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ReplayPage {
    /// Global ordinal; u64 on the wire even though SPLR7 counts are u32.
    #[ts(type = "number")]
    pub first_event: u64,
    pub event_count: u32,
    pub hash: SourceHash,
    pub first_line: u32,
    pub last_line: u32,
    /// Body layers only; MAX denotes a page containing lifecycle commands only.
    pub first_layer: u32,
    pub last_layer: u32,
    pub bounds_mm: AabbMm,
    pub physical_z_mm: [f64; 2],
}

pub fn validate_replay_index(
    pages: &[ReplayPage],
    info: &ReplayDisplayInfo,
) -> Result<(), ManufacturingError> {
    info.validate()?;
    if pages.len() != info.event_count.div_ceil(REPLAY_PAGE_EVENTS) as usize {
        return Err(corrupt("replay index page count mismatch"));
    }
    let mut first = 0u64;
    let mut line = 0;
    for page in pages {
        let remaining = u64::from(info.event_count)
            .checked_sub(first)
            .ok_or_else(|| corrupt("replay index ordinal overflow"))?;
        if page.first_event != first
            || page.event_count != remaining.min(u64::from(REPLAY_PAGE_EVENTS)) as u32
            || page.first_line < line
            || page.last_line < page.first_line
            || !page.physical_z_mm.iter().all(|n| n.is_finite())
            || page.physical_z_mm[0] > page.physical_z_mm[1]
            || (page.first_layer == u32::MAX) != (page.last_layer == u32::MAX)
            || (page.first_layer != u32::MAX
                && (page.last_layer < page.first_layer || page.last_layer >= info.layer_count))
        {
            return Err(corrupt("invalid replay page index"));
        }
        page.bounds_mm.validate().map_err(|e| corrupt(&e.message))?;
        for axis in 0..3 {
            if page.bounds_mm.min[axis] < info.bounds_mm.min[axis]
                || page.bounds_mm.max[axis] > info.bounds_mm.max[axis]
            {
                return Err(corrupt("replay page escapes document bounds"));
            }
        }
        first += u64::from(page.event_count);
        line = page.last_line;
    }
    Ok(())
}

/// Build the index with one bounded page buffer. The caller must separately run
/// full semantic admission; an index/hash alone cannot authorize a toolpath.
pub fn index_replay(
    mut reader: impl Read,
    info: &ReplayDisplayInfo,
) -> Result<Vec<ReplayPage>, ManufacturingError> {
    info.validate()?;
    let mut header = [0; REPLAY_HEADER_BYTES];
    reader
        .read_exact(&mut header)
        .map_err(|_| corrupt("replay header unavailable"))?;
    let mut pages = Vec::new();
    let mut first = 0u64;
    while first < u64::from(info.event_count) {
        let count = (u64::from(info.event_count) - first).min(u64::from(REPLAY_PAGE_EVENTS)) as u32;
        let mut hash = Sha256::new();
        let mut min_um = [i32::MAX; 3];
        let mut max_um = [i32::MIN; 3];
        let mut z_nm = [i64::MAX, i64::MIN];
        let mut first_line = 0;
        let mut last_line = 0;
        let mut first_layer = u32::MAX;
        let mut last_layer = u32::MAX;
        for i in 0..count {
            let mut r = [0; REPLAY_RECORD_BYTES];
            reader
                .read_exact(&mut r)
                .map_err(|_| corrupt("replay page unavailable"))?;
            hash.update(r);
            let rec = super::replay::ReplayRecord::decode(&r);
            for axis in 0..3 {
                min_um[axis] = min_um[axis].min(rec.position_um[axis]);
                max_um[axis] = max_um[axis].max(rec.position_um[axis]);
            }
            if i == 0 {
                first_line = rec.line;
            }
            last_line = rec.line;
            if rec.layer != super::replay::REPLAY_LIFECYCLE_LAYER {
                first_layer = first_layer.min(rec.layer);
                last_layer = if last_layer == u32::MAX {
                    rec.layer
                } else {
                    last_layer.max(rec.layer)
                };
            }
            let span_nm = if rec.has_association() {
                rec.physical_z_nm()
            } else {
                [i64::from(rec.position_um[2]) * 1_000; 2]
            };
            z_nm[0] = z_nm[0].min(span_nm[0]);
            z_nm[1] = z_nm[1].max(span_nm[1]);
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
        let z = [z_nm[0] as f64 / 1_000_000.0, z_nm[1] as f64 / 1_000_000.0];
        pages.push(ReplayPage {
            first_event: first,
            event_count: count,
            hash: SourceHash::from_digest(&hash.finalize().into()),
            first_line,
            last_line,
            first_layer,
            last_layer,
            bounds_mm: AabbMm::new(min, max).map_err(|e| corrupt(&e.message))?,
            physical_z_mm: z,
        });
        first += u64::from(count);
    }
    validate_replay_index(&pages, info)?;
    Ok(pages)
}
