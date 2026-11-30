// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

//! Layer-aligned integer columnar `PlanArena` and `SPMB v2` binary codec.
//!
//! Replaces nested `Vec<PrintLayer>` / `Vec<DepositionPath>` / `Vec<[f64; 3]>`
//! heap graphs with flat CSR tables and layer-aligned `PointPage`s:
//! - Every layer sits completely inside one `PointPage` (never split mid-layer
//!   or mid-path), keeping layer-parallel compute, routing, emission, and
//!   verification zero-copy and lock-free.
//! - XY coordinates store local `i32` nanometres (`8 B/pt`, half of `[f64; 2]`)
//!   relative to each page's `[Nm; 2]` origin, falling back to `i64` wide pages
//!   only for spans exceeding `±2.147 m`.
//! - Constant-Z paths omit per-point Z completely (`0 B/pt`), deduplicated
//!   through `HeightTable` (`HeightId`).
//! - Constant-width paths omit per-edge widths completely (`0 B/edge`).
//! - Binary codec validates magic, revision, SHA-256 checksum, lengths,
//!   alignment, enum tags, CSR monotonicity, and origin arithmetic without panic.

use super::{
    ArcRun, ConnectorRun, DepositionKind, DepositionOwner, DepositionPath, MAX_PLAN_COUNT,
    ManufacturingError, ManufacturingErrorCode, MaterialConstructionRole, MaterialDomainRef,
    OverhangRun, PrintLayer, ProcessSkinKind, WidthProfile, invalid, resource,
};
use crate::units::{DispNm, HeightId, LocalNm, MAX_NM, Nm, UnitsError, WidthNm};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::ops::Range;
use std::sync::Arc;

/// Derived columnar [`PlanArena`] cache attached to a [`super::NormalizedPrintPlan`].
/// Ignored during JSON serialization and semantic `PartialEq` comparison.
#[derive(Debug, Clone, Default)]
pub struct CachedPlanArena(pub Option<Arc<PlanArena>>);

impl PartialEq for CachedPlanArena {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl CachedPlanArena {
    pub fn none() -> Self {
        Self(None)
    }
    pub fn some(arena: Arc<PlanArena>) -> Self {
        Self(Some(arena))
    }
    pub fn as_deref(&self) -> Option<&PlanArena> {
        self.0.as_deref()
    }
}

/// Standalone binary magic for a `PlanArena` section inside `SPMB v2`.
pub const PLAN_ARENA_MAGIC: &[u8; 4] = b"SPLA";
/// `PlanArena` binary layout revision.
pub const PLAN_ARENA_REVISION: u32 = 2;
/// Target points per layer-aligned `PointPage` before opening a new page at the
/// next layer boundary.
pub const DEFAULT_TARGET_PAGE_POINTS: usize = 16_384;

/// Bitflags on [`PlanPathRow::flags`].
pub mod path_flags {
    pub const EXPOSED: u16 = 1 << 0;
    pub const CLOSED: u16 = 1 << 1;
    pub const HAS_PER_POINT_Z: u16 = 1 << 2;
    pub const HAS_PER_EDGE_WIDTH: u16 = 1 << 3;
    pub const HAS_AMS_SLOT: u16 = 1 << 4;
    pub const AMS_SLOT_SHIFT: u32 = 8;
    pub const AMS_SLOT_MASK: u16 = 0x0F00;
}

/// Deduplicated vertical layer geometry entry (`HeightTable` row).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HeightEntry {
    pub z_nm: Nm,
    pub lower_z_nm: Nm,
    pub height_nm: DispNm,
    pub section_z_nm: Nm,
}

/// Layer metadata row in [`PlanArena::layers`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlanLayerRow {
    pub index: u32,
    pub hatch_course: u32,
    pub height_id: HeightId,
    pub path_start: u32,
    pub path_count: u32,
    pub page_idx: u32,
}

/// Fixed-width path row in [`PlanArena::paths`]. Zero heap allocations per path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlanPathRow {
    pub page_idx: u32,
    pub point_start: u32,
    pub point_count: u32,
    /// Offset into `page.z_nm` when `path_flags::HAS_PER_POINT_Z` is set, else `u32::MAX`.
    pub z_start: u32,
    /// Offset into `page.width_nm` when `path_flags::HAS_PER_EDGE_WIDTH` is set, else `u32::MAX`.
    pub width_start: u32,
    /// Uniform width for constant-width paths; `WidthNm::ZERO` when per-edge widths are used.
    pub nominal_width_nm: WidthNm,
    pub physical_z_lower_nm: Nm,
    pub physical_z_upper_nm: Nm,
    pub kind: DepositionKind,
    pub owner: Option<DepositionOwner>,
    pub material_domain: Option<MaterialDomainRef>,
    pub flags: u16,
    pub arc_start: u32,
    pub arc_count: u32,
    pub connector_start: u32,
    pub connector_count: u32,
    pub overhang_start: u32,
    pub overhang_count: u32,
}

impl PlanPathRow {
    #[inline]
    pub fn is_exposed(&self) -> bool {
        (self.flags & path_flags::EXPOSED) != 0
    }

    #[inline]
    pub fn is_closed(&self) -> bool {
        (self.flags & path_flags::CLOSED) != 0
    }

    #[inline]
    pub fn has_per_point_z(&self) -> bool {
        (self.flags & path_flags::HAS_PER_POINT_Z) != 0
    }

    #[inline]
    pub fn has_per_edge_width(&self) -> bool {
        (self.flags & path_flags::HAS_PER_EDGE_WIDTH) != 0
    }

    #[inline]
    pub fn ams_slot(&self) -> Option<u8> {
        if (self.flags & path_flags::HAS_AMS_SLOT) != 0 {
            Some(((self.flags & path_flags::AMS_SLOT_MASK) >> path_flags::AMS_SLOT_SHIFT) as u8)
        } else {
            None
        }
    }

    #[inline]
    pub fn point_range(&self) -> Range<usize> {
        let start = self.point_start as usize;
        start..(start + self.point_count as usize)
    }

    #[inline]
    pub fn edge_count(&self) -> usize {
        self.point_count.saturating_sub(1) as usize
    }
}

/// One layer-aligned coordinate page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PointPage {
    pub origin: [Nm; 2],
    pub layer_start: u32,
    pub layer_count: u32,
    /// Narrow page-local `[dx, dy]` nanometre vertices (`8 B/pt`). Empty in wide mode.
    pub xy_narrow: Vec<[i32; 2]>,
    /// Wide absolute `[x, y]` nanometre vertices (`16 B/pt`). Empty in narrow mode.
    pub xy_wide: Vec<[i64; 2]>,
    /// Sparse per-point Z column (only populated for paths with `HAS_PER_POINT_Z`).
    pub z_nm: Vec<Nm>,
    /// Sparse per-edge width column (only populated for paths with `HAS_PER_EDGE_WIDTH`).
    pub width_nm: Vec<WidthNm>,
}

impl PointPage {
    #[inline]
    pub fn point_count(&self) -> usize {
        if self.xy_wide.is_empty() {
            self.xy_narrow.len()
        } else {
            self.xy_wide.len()
        }
    }

    #[inline]
    pub fn is_wide(&self) -> bool {
        !self.xy_wide.is_empty()
    }

    #[inline]
    pub fn xy_nm(&self, pt_idx: usize) -> [Nm; 2] {
        if self.xy_wide.is_empty() {
            let local = self.xy_narrow[pt_idx];
            [
                Nm(self.origin[0].0 + i64::from(local[0])),
                Nm(self.origin[1].0 + i64::from(local[1])),
            ]
        } else {
            let p = self.xy_wide[pt_idx];
            [Nm(p[0]), Nm(p[1])]
        }
    }
}

/// Complete integer columnar print-plan arena.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PlanArena {
    pub heights: Vec<HeightEntry>,
    pub layers: Vec<PlanLayerRow>,
    pub paths: Vec<PlanPathRow>,
    pub pages: Vec<PointPage>,
    pub arcs: Vec<ArcRun>,
    pub connectors: Vec<ConnectorRun>,
    pub overhangs: Vec<OverhangRun>,
}

impl PlanArena {
    pub fn empty() -> Self {
        Self::default()
    }

    #[inline]
    pub fn layer_count(&self) -> usize {
        self.layers.len()
    }

    #[inline]
    pub fn path_count(&self) -> usize {
        self.paths.len()
    }

    pub fn total_point_count(&self) -> usize {
        self.pages.iter().map(PointPage::point_count).sum()
    }

    #[inline]
    pub fn layer_height(&self, layer_idx: usize) -> HeightEntry {
        self.heights[self.layers[layer_idx].height_id.0 as usize]
    }

    #[inline]
    pub fn layer_paths(&self, layer_idx: usize) -> &[PlanPathRow] {
        let row = &self.layers[layer_idx];
        let start = row.path_start as usize;
        &self.paths[start..(start + row.path_count as usize)]
    }

    /// Absolute `[x, y, z]` nanometre coordinate of vertex `local_pt_idx` within `path`.
    #[inline]
    pub fn path_point_nm(
        &self,
        layer_idx: usize,
        path: &PlanPathRow,
        local_pt_idx: usize,
    ) -> [Nm; 3] {
        let page = &self.pages[path.page_idx as usize];
        let [x, y] = page.xy_nm(path.point_start as usize + local_pt_idx);
        let z = if path.has_per_point_z() {
            page.z_nm[path.z_start as usize + local_pt_idx]
        } else {
            self.heights[self.layers[layer_idx].height_id.0 as usize].z_nm
        };
        [x, y, z]
    }

    /// Width of edge `edge_idx` within `path`.
    #[inline]
    pub fn path_edge_width_nm(&self, path: &PlanPathRow, edge_idx: usize) -> WidthNm {
        if path.has_per_edge_width() {
            let page = &self.pages[path.page_idx as usize];
            page.width_nm[path.width_start as usize + edge_idx]
        } else {
            path.nominal_width_nm
        }
    }

    #[inline]
    pub fn path_arcs(&self, path: &PlanPathRow) -> &[ArcRun] {
        let start = path.arc_start as usize;
        &self.arcs[start..(start + path.arc_count as usize)]
    }

    #[inline]
    pub fn path_connectors(&self, path: &PlanPathRow) -> &[ConnectorRun] {
        let start = path.connector_start as usize;
        &self.connectors[start..(start + path.connector_count as usize)]
    }

    #[inline]
    pub fn path_overhangs(&self, path: &PlanPathRow) -> &[OverhangRun] {
        let start = path.overhang_start as usize;
        &self.overhangs[start..(start + path.overhang_count as usize)]
    }

    /// Validate all table indices, CSR monotonicity, page bounds, and coordinate ranges.
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        let mut expected_path = 0u32;
        for (idx, layer) in self.layers.iter().enumerate() {
            if (layer.height_id.0 as usize) >= self.heights.len() {
                return Err(corrupt("plan arena layer references invalid height_id"));
            }
            if (layer.page_idx as usize) >= self.pages.len() {
                return Err(corrupt("plan arena layer references invalid page_idx"));
            }
            if layer.path_start != expected_path {
                return Err(corrupt("plan arena layer path_start is not contiguous"));
            }
            expected_path = expected_path
                .checked_add(layer.path_count)
                .ok_or_else(|| corrupt("plan arena path count overflow"))?;
            let page = &self.pages[layer.page_idx as usize];
            let l_u32 = idx as u32;
            let page_end = page
                .layer_start
                .checked_add(page.layer_count)
                .ok_or_else(|| corrupt("plan arena page layer range overflow"))?;
            if l_u32 < page.layer_start || l_u32 >= page_end {
                return Err(corrupt("plan arena layer outside its page's layer range"));
            }
        }
        if expected_path as usize != self.paths.len() {
            return Err(corrupt("plan arena path table count mismatch"));
        }

        for page in &self.pages {
            if !page.xy_narrow.is_empty() && !page.xy_wide.is_empty() {
                return Err(corrupt(
                    "plan arena page cannot hold both narrow and wide xy",
                ));
            }
            if page.origin[0].0.abs() > MAX_NM || page.origin[1].0.abs() > MAX_NM {
                return Err(corrupt("plan arena page origin out of range"));
            }
            if page.xy_wide.is_empty() {
                for &[dx, dy] in &page.xy_narrow {
                    if page.origin[0].checked_add_local(LocalNm(dx)).is_none()
                        || page.origin[1].checked_add_local(LocalNm(dy)).is_none()
                    {
                        return Err(corrupt("plan arena narrow point addition overflow"));
                    }
                }
            } else {
                for &[x, y] in &page.xy_wide {
                    if x.abs() > MAX_NM || y.abs() > MAX_NM {
                        return Err(corrupt("plan arena wide point out of range"));
                    }
                }
            }
        }

        for path in &self.paths {
            if path.point_count < 2 {
                return Err(corrupt("plan arena path has fewer than 2 points"));
            }
            let page = self
                .pages
                .get(path.page_idx as usize)
                .ok_or_else(|| corrupt("plan arena path page_idx out of bounds"))?;
            let pt_end = path
                .point_start
                .checked_add(path.point_count)
                .ok_or_else(|| corrupt("plan arena point range overflow"))?;
            if pt_end as usize > page.point_count() {
                return Err(corrupt("plan arena path points exceed page length"));
            }
            if path.has_per_point_z() {
                let z_end = path
                    .z_start
                    .checked_add(path.point_count)
                    .ok_or_else(|| corrupt("plan arena z range overflow"))?;
                if z_end as usize > page.z_nm.len() {
                    return Err(corrupt("plan arena path z_nm exceeds page length"));
                }
            }
            if path.has_per_edge_width() {
                let w_end = path
                    .width_start
                    .checked_add(path.point_count - 1)
                    .ok_or_else(|| corrupt("plan arena width range overflow"))?;
                if w_end as usize > page.width_nm.len() {
                    return Err(corrupt("plan arena path width_nm exceeds page length"));
                }
            } else if path.nominal_width_nm.0 == 0 {
                return Err(corrupt("plan arena uniform path width must be positive"));
            }
            let check_span =
                |start: u32, count: u32, total: usize| -> Result<(), ManufacturingError> {
                    let end = start
                        .checked_add(count)
                        .ok_or_else(|| corrupt("plan arena sidecar range overflow"))?;
                    if end as usize > total {
                        return Err(corrupt("plan arena sidecar range out of bounds"));
                    }
                    Ok(())
                };
            check_span(path.arc_start, path.arc_count, self.arcs.len())?;
            check_span(
                path.connector_start,
                path.connector_count,
                self.connectors.len(),
            )?;
            check_span(
                path.overhang_start,
                path.overhang_count,
                self.overhangs.len(),
            )?;
        }
        Ok(())
    }

    /// Encode this `PlanArena` into a self-validating binary stream with SHA-256 integrity.
    pub fn encode(&self, out: &mut impl Write) -> io::Result<()> {
        let mut exact_bytes = 28usize
            + self.heights.len() * 32
            + self.layers.len() * 24
            + self.paths.len() * 76
            + self.arcs.len() * 25
            + self.connectors.len() * 8
            + self.overhangs.len() * 9;
        for page in &self.pages {
            exact_bytes +=
                40 + if page.is_wide() {
                    page.xy_wide.len() * 16
                } else {
                    page.xy_narrow.len() * 8
                } + page.z_nm.len() * 8
                    + page.width_nm.len() * 4;
        }
        let mut payload = Vec::with_capacity(exact_bytes);
        write_u32(&mut payload, self.heights.len() as u32)?;
        write_u32(&mut payload, self.layers.len() as u32)?;
        write_u32(&mut payload, self.paths.len() as u32)?;
        write_u32(&mut payload, self.pages.len() as u32)?;
        write_u32(&mut payload, self.arcs.len() as u32)?;
        write_u32(&mut payload, self.connectors.len() as u32)?;
        write_u32(&mut payload, self.overhangs.len() as u32)?;

        for h in &self.heights {
            write_i64(&mut payload, h.z_nm.0)?;
            write_i64(&mut payload, h.lower_z_nm.0)?;
            write_i64(&mut payload, h.height_nm.0)?;
            write_i64(&mut payload, h.section_z_nm.0)?;
        }
        for l in &self.layers {
            write_u32(&mut payload, l.index)?;
            write_u32(&mut payload, l.hatch_course)?;
            write_u32(&mut payload, l.height_id.0)?;
            write_u32(&mut payload, l.path_start)?;
            write_u32(&mut payload, l.path_count)?;
            write_u32(&mut payload, l.page_idx)?;
        }
        for p in &self.paths {
            write_u32(&mut payload, p.page_idx)?;
            write_u32(&mut payload, p.point_start)?;
            write_u32(&mut payload, p.point_count)?;
            write_u32(&mut payload, p.z_start)?;
            write_u32(&mut payload, p.width_start)?;
            write_u32(&mut payload, p.nominal_width_nm.0)?;
            write_i64(&mut payload, p.physical_z_lower_nm.0)?;
            write_i64(&mut payload, p.physical_z_upper_nm.0)?;
            payload.push(encode_kind(p.kind));
            let (owner_tag, owner_sub, owner_region) = encode_owner(p.owner);
            payload.push(owner_tag);
            payload.push(owner_sub);
            let (dom_tag, dom_idx) = encode_material_domain(p.material_domain);
            payload.push(dom_tag);
            write_u16(&mut payload, owner_region)?;
            write_u16(&mut payload, dom_idx)?;
            write_u16(&mut payload, p.flags)?;
            write_u16(&mut payload, 0)?; // reserved padding
            write_u32(&mut payload, p.arc_start)?;
            write_u32(&mut payload, p.arc_count)?;
            write_u32(&mut payload, p.connector_start)?;
            write_u32(&mut payload, p.connector_count)?;
            write_u32(&mut payload, p.overhang_start)?;
            write_u32(&mut payload, p.overhang_count)?;
        }
        for page in &self.pages {
            write_i64(&mut payload, page.origin[0].0)?;
            write_i64(&mut payload, page.origin[1].0)?;
            write_u32(&mut payload, page.layer_start)?;
            write_u32(&mut payload, page.layer_count)?;
            let wide_flag: u32 = if page.is_wide() { 1 } else { 0 };
            write_u32(&mut payload, wide_flag)?;
            write_u32(&mut payload, page.point_count() as u32)?;
            write_u32(&mut payload, page.z_nm.len() as u32)?;
            write_u32(&mut payload, page.width_nm.len() as u32)?;
            if page.is_wide() {
                for &[x, y] in &page.xy_wide {
                    write_i64(&mut payload, x)?;
                    write_i64(&mut payload, y)?;
                }
            } else {
                for &[x, y] in &page.xy_narrow {
                    write_i32(&mut payload, x)?;
                    write_i32(&mut payload, y)?;
                }
            }
            for z in &page.z_nm {
                write_i64(&mut payload, z.0)?;
            }
            for w in &page.width_nm {
                write_u32(&mut payload, w.0)?;
            }
        }
        for a in &self.arcs {
            write_u32(&mut payload, a.first)?;
            write_u32(&mut payload, a.last)?;
            payload.extend_from_slice(&a.center_mm[0].to_le_bytes());
            payload.extend_from_slice(&a.center_mm[1].to_le_bytes());
            payload.push(u8::from(a.clockwise));
        }
        for c in &self.connectors {
            write_u32(&mut payload, c.first)?;
            write_u32(&mut payload, c.last)?;
        }
        for o in &self.overhangs {
            write_u32(&mut payload, o.first)?;
            write_u32(&mut payload, o.last)?;
            payload.push(o.band);
        }

        let hash: [u8; 32] = Sha256::digest(&payload).into();
        out.write_all(PLAN_ARENA_MAGIC)?;
        out.write_all(&PLAN_ARENA_REVISION.to_le_bytes())?;
        out.write_all(&(payload.len() as u64).to_le_bytes())?;
        out.write_all(&hash)?;
        out.write_all(&payload)?;
        Ok(())
    }

    /// Decode and strictly validate a `PlanArena` from binary bytes bounded by `max_bytes`.
    pub fn decode(reader: &mut impl Read, max_bytes: usize) -> Result<Self, ManufacturingError> {
        let mut header = [0u8; 4 + 4 + 8 + 32];
        reader
            .read_exact(&mut header)
            .map_err(|_| corrupt("plan arena header is truncated"))?;
        if &header[..4] != PLAN_ARENA_MAGIC {
            return Err(corrupt("invalid plan arena magic"));
        }
        let rev = u32::from_le_bytes(header[4..8].try_into().unwrap());
        if rev != PLAN_ARENA_REVISION {
            return Err(invalid("unsupported plan arena revision"));
        }
        let payload_len = u64::from_le_bytes(header[8..16].try_into().unwrap());
        let payload_len = usize::try_from(payload_len)
            .ok()
            .filter(|&n| n <= max_bytes)
            .ok_or_else(|| resource("plan arena payload exceeds allowed byte limit"))?;
        let expected_hash = &header[16..48];

        let mut payload = Vec::new();
        payload
            .try_reserve_exact(payload_len)
            .map_err(|_| resource("plan arena allocation refused"))?;
        payload.resize(payload_len, 0);
        reader
            .read_exact(&mut payload)
            .map_err(|_| corrupt("plan arena payload is truncated"))?;

        let actual_hash: [u8; 32] = Sha256::digest(&payload).into();
        if actual_hash.as_slice() != expected_hash {
            return Err(corrupt("plan arena SHA-256 checksum mismatch"));
        }

        let mut cur = Cursor::new(&payload);
        let height_count = cur.read_u32()? as usize;
        let layer_count = cur.read_u32()? as usize;
        let path_count = cur.read_u32()? as usize;
        let page_count = cur.read_u32()? as usize;
        let arc_count = cur.read_u32()? as usize;
        let connector_count = cur.read_u32()? as usize;
        let overhang_count = cur.read_u32()? as usize;

        let mut heights = alloc_checked(height_count, 32, cur.remaining())?;
        for _ in 0..height_count {
            heights.push(HeightEntry {
                z_nm: Nm(cur.read_i64()?),
                lower_z_nm: Nm(cur.read_i64()?),
                height_nm: DispNm(cur.read_i64()?),
                section_z_nm: Nm(cur.read_i64()?),
            });
        }

        let mut layers = alloc_checked(layer_count, 24, cur.remaining())?;
        for _ in 0..layer_count {
            layers.push(PlanLayerRow {
                index: cur.read_u32()?,
                hatch_course: cur.read_u32()?,
                height_id: HeightId(cur.read_u32()?),
                path_start: cur.read_u32()?,
                path_count: cur.read_u32()?,
                page_idx: cur.read_u32()?,
            });
        }

        let mut paths = alloc_checked(path_count, 76, cur.remaining())?;
        for _ in 0..path_count {
            let page_idx = cur.read_u32()?;
            let point_start = cur.read_u32()?;
            let point_count = cur.read_u32()?;
            let z_start = cur.read_u32()?;
            let width_start = cur.read_u32()?;
            let nominal_width_nm = WidthNm(cur.read_u32()?);
            let physical_z_lower_nm = Nm(cur.read_i64()?);
            let physical_z_upper_nm = Nm(cur.read_i64()?);
            let kind = decode_kind(cur.read_u8()?)?;
            let owner_tag = cur.read_u8()?;
            let owner_sub = cur.read_u8()?;
            let dom_tag = cur.read_u8()?;
            let owner_region = cur.read_u16()?;
            let dom_idx = cur.read_u16()?;
            let flags = cur.read_u16()?;
            let reserved = cur.read_u16()?;
            if reserved != 0 {
                return Err(corrupt("plan arena path reserved field must be zero"));
            }
            let owner = decode_owner(owner_tag, owner_sub, owner_region)?;
            let material_domain = decode_material_domain(dom_tag, dom_idx)?;
            let arc_start = cur.read_u32()?;
            let arc_count = cur.read_u32()?;
            let connector_start = cur.read_u32()?;
            let connector_count = cur.read_u32()?;
            let overhang_start = cur.read_u32()?;
            let overhang_count = cur.read_u32()?;
            paths.push(PlanPathRow {
                page_idx,
                point_start,
                point_count,
                z_start,
                width_start,
                nominal_width_nm,
                physical_z_lower_nm,
                physical_z_upper_nm,
                kind,
                owner,
                material_domain,
                flags,
                arc_start,
                arc_count,
                connector_start,
                connector_count,
                overhang_start,
                overhang_count,
            });
        }

        let mut pages = alloc_checked(page_count, 40, cur.remaining())?;
        for _ in 0..page_count {
            let ox = Nm(cur.read_i64()?);
            let oy = Nm(cur.read_i64()?);
            let layer_start = cur.read_u32()?;
            let layer_count = cur.read_u32()?;
            let wide_flag = cur.read_u32()?;
            let pt_count = cur.read_u32()? as usize;
            let z_count = cur.read_u32()? as usize;
            let w_count = cur.read_u32()? as usize;
            let (xy_narrow, xy_wide) = match wide_flag {
                0 => {
                    let mut narrow = alloc_checked(pt_count, 8, cur.remaining())?;
                    let raw = cur.read_slice(pt_count * 8)?;
                    for chunk in raw.as_chunks::<8>().0 {
                        narrow.push([
                            i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]),
                            i32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]),
                        ]);
                    }
                    (narrow, Vec::new())
                }
                1 => {
                    let mut wide = alloc_checked(pt_count, 16, cur.remaining())?;
                    let raw = cur.read_slice(pt_count * 16)?;
                    for chunk in raw.as_chunks::<16>().0 {
                        wide.push([
                            i64::from_le_bytes(chunk[0..8].try_into().unwrap()),
                            i64::from_le_bytes(chunk[8..16].try_into().unwrap()),
                        ]);
                    }
                    (Vec::new(), wide)
                }
                _ => return Err(corrupt("plan arena page wide flag invalid")),
            };
            let mut z_nm = alloc_checked(z_count, 8, cur.remaining())?;
            let z_raw = cur.read_slice(z_count * 8)?;
            for &chunk in z_raw.as_chunks::<8>().0 {
                z_nm.push(Nm(i64::from_le_bytes(chunk)));
            }
            let mut width_nm = alloc_checked(w_count, 4, cur.remaining())?;
            let w_raw = cur.read_slice(w_count * 4)?;
            for &chunk in w_raw.as_chunks::<4>().0 {
                width_nm.push(WidthNm(u32::from_le_bytes(chunk)));
            }
            pages.push(PointPage {
                origin: [ox, oy],
                layer_start,
                layer_count,
                xy_narrow,
                xy_wide,
                z_nm,
                width_nm,
            });
        }

        let mut arcs = alloc_checked(arc_count, 25, cur.remaining())?;
        for _ in 0..arc_count {
            let first = cur.read_u32()?;
            let last = cur.read_u32()?;
            let cx = cur.read_f64()?;
            let cy = cur.read_f64()?;
            let cw = match cur.read_u8()? {
                0 => false,
                1 => true,
                _ => return Err(corrupt("plan arena arc clockwise flag invalid")),
            };
            if !cx.is_finite() || !cy.is_finite() {
                return Err(corrupt("plan arena arc center is not finite"));
            }
            arcs.push(ArcRun {
                first,
                last,
                center_mm: [cx, cy],
                clockwise: cw,
            });
        }

        let mut connectors = alloc_checked(connector_count, 8, cur.remaining())?;
        for _ in 0..connector_count {
            connectors.push(ConnectorRun {
                first: cur.read_u32()?,
                last: cur.read_u32()?,
            });
        }

        let mut overhangs = alloc_checked(overhang_count, 9, cur.remaining())?;
        for _ in 0..overhang_count {
            let first = cur.read_u32()?;
            let last = cur.read_u32()?;
            let band = cur.read_u8()?;
            if !(1..=4).contains(&band) {
                return Err(corrupt("plan arena overhang band out of 1..=4"));
            }
            overhangs.push(OverhangRun { first, last, band });
        }

        if cur.remaining() != 0 {
            return Err(corrupt("plan arena has trailing unconsumed bytes"));
        }

        let arena = Self {
            heights,
            layers,
            paths,
            pages,
            arcs,
            connectors,
            overhangs,
        };
        arena.validate()?;
        Ok(arena)
    }

    /// Pack a slice of [`PrintLayer`]s into a layer-aligned `1 nm` [`PlanArena`].
    pub fn from_layers(layers: &[PrintLayer]) -> Result<Self, ManufacturingError> {
        struct ConvertedPath {
            pts: Vec<[Nm; 3]>,
            nominal_width: WidthNm,
            per_edge_widths: Option<Vec<WidthNm>>,
            physical_z: [Nm; 2],
        }
        let mut builder = PlanArenaBuilder::default();
        let mut pts_buf: Vec<[Nm; 3]> = Vec::new();
        let mut widths_buf: Vec<WidthNm> = Vec::new();
        for layer in layers {
            let z_nm = Nm::from_mm(layer.z_mm).map_err(UnitsError::into_manufacturing_error)?;
            let lower_z_nm =
                Nm::from_mm(layer.lower_z_mm).map_err(UnitsError::into_manufacturing_error)?;
            let height_nm = z_nm
                .checked_sub(lower_z_nm)
                .ok_or_else(|| invalid("layer height overflow"))?;
            let section_z_nm =
                Nm::from_mm(layer.section_z_mm).map_err(UnitsError::into_manufacturing_error)?;
            let height = HeightEntry {
                z_nm,
                lower_z_nm,
                height_nm,
                section_z_nm,
            };
            // Convert every path's points and widths into Nm / WidthNm.
            let mut layer_inputs_storage: Vec<ConvertedPath> =
                Vec::with_capacity(layer.paths.len());
            for path in &layer.paths {
                pts_buf.clear();
                pts_buf.reserve(path.points_mm.len());
                for &[x, y, z] in &path.points_mm {
                    pts_buf.push([
                        Nm::from_mm(x).map_err(UnitsError::into_manufacturing_error)?,
                        Nm::from_mm(y).map_err(UnitsError::into_manufacturing_error)?,
                        Nm::from_mm(z).map_err(UnitsError::into_manufacturing_error)?,
                    ]);
                }
                let (nominal_width_nm, per_edge) = match &path.width {
                    WidthProfile::Constant { width_mm } => (
                        WidthNm::from_mm(*width_mm)
                            .map_err(UnitsError::into_manufacturing_error)?,
                        None,
                    ),
                    WidthProfile::PerEdge { widths_mm } => {
                        widths_buf.clear();
                        widths_buf.reserve(widths_mm.len());
                        for &w in widths_mm {
                            widths_buf.push(
                                WidthNm::from_mm(w)
                                    .map_err(UnitsError::into_manufacturing_error)?,
                            );
                        }
                        (WidthNm::ZERO, Some(widths_buf.clone()))
                    }
                };
                let physical_z_nm = [
                    Nm::from_mm(path.physical_z_mm[0])
                        .map_err(UnitsError::into_manufacturing_error)?,
                    Nm::from_mm(path.physical_z_mm[1])
                        .map_err(UnitsError::into_manufacturing_error)?,
                ];
                layer_inputs_storage.push(ConvertedPath {
                    pts: pts_buf.clone(),
                    nominal_width: nominal_width_nm,
                    per_edge_widths: per_edge,
                    physical_z: physical_z_nm,
                });
            }
            let inputs: Vec<ArenaPathInput<'_>> = layer
                .paths
                .iter()
                .zip(&layer_inputs_storage)
                .map(|(path, conv)| ArenaPathInput {
                    points_nm: conv.pts.as_slice(),
                    nominal_width_nm: conv.nominal_width,
                    per_edge_widths_nm: conv.per_edge_widths.as_deref(),
                    physical_z_nm: conv.physical_z,
                    kind: path.kind,
                    owner: path.owner,
                    material_domain: path.material_domain,
                    exposed: path.exposed,
                    arcs: &path.arcs,
                    connectors: &path.connectors,
                    overhangs: &path.overhangs,
                    ams_slot: path.ams_slot,
                })
                .collect();
            builder.push_layer(layer.index, layer.hatch_course, height, &inputs)?;
        }
        builder.finish()
    }

    /// Hydrate `PrintLayer::paths` and layer heights directly from this validated
    /// binary `PlanArena` without parsing any path JSON (used by `SPMB v2` decode).
    pub fn hydrate_layers(&self, layers: &mut [PrintLayer]) -> Result<(), ManufacturingError> {
        self.apply_to_layers(layers, true)
    }

    /// Synchronize existing `PrintLayer`s onto this `PlanArena`'s exact `1 nm` lattice
    /// so in-memory plans match `SPMB v2` storage bit-for-bit.
    pub fn sync_layers(&self, layers: &mut [PrintLayer]) -> Result<(), ManufacturingError> {
        self.apply_to_layers(layers, false)
    }

    /// Canonicalize `PrintLayer` heights, path coordinates, widths, and layer
    /// witnesses onto the exact `1 nm` lattice directly in place with zero
    /// intermediate `PlanArena` allocations (used before realization so routing,
    /// seam selection, and arc attachment see the final `1 nm` lattice).
    pub fn canonicalize_layers_in_place(
        layers: &mut [PrintLayer],
    ) -> Result<(), ManufacturingError> {
        let snap_nm = |v: f64| -> Result<f64, ManufacturingError> {
            Nm::from_mm(v)
                .map(Nm::to_mm)
                .map_err(UnitsError::into_manufacturing_error)
        };
        let snap_width = |w: f64| -> Result<f64, ManufacturingError> {
            WidthNm::from_mm(w)
                .map(WidthNm::to_mm)
                .map_err(UnitsError::into_manufacturing_error)
        };
        for layer in layers.iter_mut() {
            let old_z = layer.z_mm;
            layer.z_mm = snap_nm(layer.z_mm)?;
            layer.lower_z_mm = snap_nm(layer.lower_z_mm)?;
            layer.height_mm = snap_nm(layer.height_mm)?;
            layer.section_z_mm = snap_nm(layer.section_z_mm)?;
            for domain in &mut layer.skin_command_fits {
                for fit in &mut domain.fits {
                    for pt in fit.required_mm.iter_mut().chain(&mut fit.fitted_mm) {
                        if pt[2] == old_z {
                            pt[2] = layer.z_mm;
                        }
                    }
                }
            }
            for plate in &mut layer.region_coverage.process_diaphragms {
                plate.physical_z_mm[0] = snap_nm(plate.physical_z_mm[0])?;
                plate.physical_z_mm[1] = snap_nm(plate.physical_z_mm[1])?;
            }
            for iface in &mut layer.region_coverage.process_interfaces {
                iface.coordinate_mm = snap_nm(iface.coordinate_mm)?;
                for seg in &mut iface.centerlines_mm {
                    for pt in seg {
                        pt[0] = snap_nm(pt[0])?;
                        pt[1] = snap_nm(pt[1])?;
                    }
                }
                for pair in &mut iface.endpoint_bonds {
                    for bond in pair {
                        match bond {
                            super::ProcessEndpointBond::Wall { wall_segment_mm } => {
                                for pt in wall_segment_mm {
                                    pt[0] = snap_nm(pt[0])?;
                                    pt[1] = snap_nm(pt[1])?;
                                }
                            }
                            super::ProcessEndpointBond::Skin {
                                skin_segment_mm,
                                wall_segment_mm,
                                ..
                            } => {
                                for pt in
                                    skin_segment_mm.iter_mut().chain(wall_segment_mm.iter_mut())
                                {
                                    pt[0] = snap_nm(pt[0])?;
                                    pt[1] = snap_nm(pt[1])?;
                                }
                            }
                        }
                    }
                }
            }
            for path in &mut layer.paths {
                path.physical_z_mm[0] = snap_nm(path.physical_z_mm[0])?;
                path.physical_z_mm[1] = snap_nm(path.physical_z_mm[1])?;
                match &mut path.width {
                    WidthProfile::Constant { width_mm } => {
                        *width_mm = snap_width(*width_mm)?;
                    }
                    WidthProfile::PerEdge { widths_mm } => {
                        for w in widths_mm.iter_mut() {
                            *w = snap_width(*w)?;
                        }
                    }
                }
                for pt in &mut path.points_mm {
                    pt[0] = snap_nm(pt[0])?;
                    pt[1] = snap_nm(pt[1])?;
                    pt[2] = snap_nm(pt[2])?;
                }
            }
        }
        Ok(())
    }

    fn apply_to_layers(
        &self,
        layers: &mut [PrintLayer],
        require_empty_paths: bool,
    ) -> Result<(), ManufacturingError> {
        if layers.len() != self.layers.len() {
            return Err(corrupt(
                "plan arena layer count disagrees with bundle envelope",
            ));
        }
        let mut total_segments: usize = 0;
        for (layer_idx, layer) in layers.iter_mut().enumerate() {
            let row = &self.layers[layer_idx];
            if row.index != layer.index || row.hatch_course != layer.hatch_course {
                return Err(corrupt(
                    "plan arena layer index/course disagrees with bundle envelope",
                ));
            }
            if require_empty_paths && !layer.paths.is_empty() {
                return Err(corrupt(
                    "SPMB v2 envelope cannot carry inline DepositionPath arrays",
                ));
            }
            let old_z = layer.z_mm;
            let height = self.heights[row.height_id.0 as usize];
            layer.z_mm = height.z_nm.to_mm();
            layer.lower_z_mm = height.lower_z_nm.to_mm();
            layer.height_mm = height.height_nm.to_mm();
            layer.section_z_mm = height.section_z_nm.to_mm();
            if !require_empty_paths {
                let snap_nm = |v: f64| -> Result<f64, ManufacturingError> {
                    Nm::from_mm(v)
                        .map(Nm::to_mm)
                        .map_err(UnitsError::into_manufacturing_error)
                };
                for domain in &mut layer.skin_command_fits {
                    for fit in &mut domain.fits {
                        for pt in fit.required_mm.iter_mut().chain(&mut fit.fitted_mm) {
                            if pt[2] == old_z {
                                pt[2] = layer.z_mm;
                            }
                        }
                    }
                }
                for plate in &mut layer.region_coverage.process_diaphragms {
                    plate.physical_z_mm[0] = snap_nm(plate.physical_z_mm[0])?;
                    plate.physical_z_mm[1] = snap_nm(plate.physical_z_mm[1])?;
                }
                for iface in &mut layer.region_coverage.process_interfaces {
                    iface.coordinate_mm = snap_nm(iface.coordinate_mm)?;
                    for seg in &mut iface.centerlines_mm {
                        for pt in seg {
                            pt[0] = snap_nm(pt[0])?;
                            pt[1] = snap_nm(pt[1])?;
                        }
                    }
                    for pair in &mut iface.endpoint_bonds {
                        for bond in pair {
                            match bond {
                                super::ProcessEndpointBond::Wall { wall_segment_mm } => {
                                    for pt in wall_segment_mm {
                                        pt[0] = snap_nm(pt[0])?;
                                        pt[1] = snap_nm(pt[1])?;
                                    }
                                }
                                super::ProcessEndpointBond::Skin {
                                    skin_segment_mm,
                                    wall_segment_mm,
                                    ..
                                } => {
                                    for pt in skin_segment_mm.iter_mut().chain(wall_segment_mm) {
                                        pt[0] = snap_nm(pt[0])?;
                                        pt[1] = snap_nm(pt[1])?;
                                    }
                                }
                            }
                        }
                    }
                }
            }

            let path_rows = self.layer_paths(layer_idx);
            let mut hydrated = Vec::new();
            hydrated
                .try_reserve_exact(path_rows.len())
                .map_err(|_| resource("plan arena layer path allocation refused"))?;
            let layer_z_mm = layer.z_mm;

            for prow in path_rows {
                let pt_count = prow.point_count as usize;
                total_segments = total_segments
                    .checked_add(pt_count - 1)
                    .filter(|&s| s <= MAX_PLAN_COUNT)
                    .ok_or_else(|| resource("deposition segment limit exceeded"))?;

                let page = &self.pages[prow.page_idx as usize];
                let pt_start = prow.point_start as usize;
                let mut points_mm = Vec::new();
                points_mm
                    .try_reserve_exact(pt_count)
                    .map_err(|_| resource("plan arena point allocation refused"))?;
                let ox = page.origin[0].0;
                let oy = page.origin[1].0;
                if page.xy_wide.is_empty() {
                    let xy = &page.xy_narrow[pt_start..pt_start + pt_count];
                    if prow.has_per_point_z() {
                        let z_start = prow.z_start as usize;
                        let zs = &page.z_nm[z_start..z_start + pt_count];
                        for (&[dx, dy], &z) in xy.iter().zip(zs) {
                            points_mm.push([
                                Nm(ox + i64::from(dx)).to_mm(),
                                Nm(oy + i64::from(dy)).to_mm(),
                                z.to_mm(),
                            ]);
                        }
                    } else {
                        for &[dx, dy] in xy {
                            points_mm.push([
                                Nm(ox + i64::from(dx)).to_mm(),
                                Nm(oy + i64::from(dy)).to_mm(),
                                layer_z_mm,
                            ]);
                        }
                    }
                } else {
                    let xy = &page.xy_wide[pt_start..pt_start + pt_count];
                    if prow.has_per_point_z() {
                        let z_start = prow.z_start as usize;
                        let zs = &page.z_nm[z_start..z_start + pt_count];
                        for (&[dx, dy], &z) in xy.iter().zip(zs) {
                            points_mm.push([Nm(ox + dx).to_mm(), Nm(oy + dy).to_mm(), z.to_mm()]);
                        }
                    } else {
                        for &[dx, dy] in xy {
                            points_mm.push([Nm(ox + dx).to_mm(), Nm(oy + dy).to_mm(), layer_z_mm]);
                        }
                    }
                }

                let width = if prow.has_per_edge_width() {
                    let w_start = prow.width_start as usize;
                    let w_count = pt_count - 1;
                    let mut widths_mm = Vec::new();
                    widths_mm
                        .try_reserve_exact(w_count)
                        .map_err(|_| resource("plan arena width allocation refused"))?;
                    for &w in &page.width_nm[w_start..w_start + w_count] {
                        widths_mm.push(w.to_mm());
                    }
                    WidthProfile::PerEdge { widths_mm }
                } else {
                    WidthProfile::Constant {
                        width_mm: prow.nominal_width_nm.to_mm(),
                    }
                };

                hydrated.push(DepositionPath {
                    material_domain: prow.material_domain,
                    kind: prow.kind,
                    owner: prow.owner,
                    width,
                    physical_z_mm: [
                        prow.physical_z_lower_nm.to_mm(),
                        prow.physical_z_upper_nm.to_mm(),
                    ],
                    points_mm,
                    arcs: self.path_arcs(prow).to_vec(),
                    exposed: prow.is_exposed(),
                    connectors: self.path_connectors(prow).to_vec(),
                    overhangs: self.path_overhangs(prow).to_vec(),
                    ams_slot: prow.ams_slot(),
                });
            }
            layer.paths = hydrated;
        }
        Ok(())
    }
}

/// Input descriptor for appending one path to a layer in [`PlanArenaBuilder`].
pub struct ArenaPathInput<'a> {
    pub points_nm: &'a [[Nm; 3]],
    pub nominal_width_nm: WidthNm,
    pub per_edge_widths_nm: Option<&'a [WidthNm]>,
    pub physical_z_nm: [Nm; 2],
    pub kind: DepositionKind,
    pub owner: Option<DepositionOwner>,
    pub material_domain: Option<MaterialDomainRef>,
    pub exposed: bool,
    pub arcs: &'a [ArcRun],
    pub connectors: &'a [ConnectorRun],
    pub overhangs: &'a [OverhangRun],
    pub ams_slot: Option<u8>,
}

/// Layer-aligned builder for [`PlanArena`].
///
/// Automatically deduplicates `HeightEntry`, packs layers into layer-aligned
/// `PointPage`s, picks narrow `i32` pages whenever coordinates fit in `i32`
/// around the page origin, and omits constant-Z and uniform-width columns.
pub struct PlanArenaBuilder {
    target_page_points: usize,
    height_map: HashMap<HeightEntry, HeightId>,
    arena: PlanArena,
    // Buffered layers currently accumulating into the open page.
    pending_layers: Vec<PendingLayer>,
    pending_points: usize,
    pending_min: [i64; 2],
    pending_max: [i64; 2],
}

struct PendingLayer {
    index: u32,
    hatch_course: u32,
    height_id: HeightId,
    layer_z_nm: Nm,
    paths: Vec<PendingPath>,
}

struct PendingPath {
    points_nm: Vec<[Nm; 3]>,
    nominal_width_nm: WidthNm,
    per_edge_widths_nm: Option<Vec<WidthNm>>,
    physical_z_nm: [Nm; 2],
    kind: DepositionKind,
    owner: Option<DepositionOwner>,
    material_domain: Option<MaterialDomainRef>,
    exposed: bool,
    arcs: Vec<ArcRun>,
    connectors: Vec<ConnectorRun>,
    overhangs: Vec<OverhangRun>,
    ams_slot: Option<u8>,
}

impl Default for PlanArenaBuilder {
    fn default() -> Self {
        Self::new(DEFAULT_TARGET_PAGE_POINTS)
    }
}

impl PlanArenaBuilder {
    pub fn new(target_page_points: usize) -> Self {
        Self {
            target_page_points: target_page_points.max(1),
            height_map: HashMap::new(),
            arena: PlanArena::empty(),
            pending_layers: Vec::new(),
            pending_points: 0,
            pending_min: [i64::MAX; 2],
            pending_max: [i64::MIN; 2],
        }
    }

    fn intern_height(&mut self, entry: HeightEntry) -> Result<HeightId, ManufacturingError> {
        if let Some(&id) = self.height_map.get(&entry) {
            return Ok(id);
        }
        let id = HeightId(
            u32::try_from(self.arena.heights.len())
                .map_err(|_| resource("plan arena height table overflow"))?,
        );
        self.arena.heights.push(entry);
        self.height_map.insert(entry, id);
        Ok(id)
    }

    /// Push one complete layer (never split across pages).
    pub fn push_layer(
        &mut self,
        index: u32,
        hatch_course: u32,
        height: HeightEntry,
        paths: &[ArenaPathInput<'_>],
    ) -> Result<(), ManufacturingError> {
        let mut layer_points = 0usize;
        let mut lmin = [i64::MAX; 2];
        let mut lmax = [i64::MIN; 2];
        for p in paths {
            if p.points_nm.len() < 2 {
                return Err(invalid("plan arena path requires at least 2 points"));
            }
            if let Some(widths) = p.per_edge_widths_nm
                && widths.len() != p.points_nm.len() - 1
            {
                return Err(invalid("per-edge widths count must equal point_count - 1"));
            }
            layer_points = layer_points
                .checked_add(p.points_nm.len())
                .ok_or_else(|| resource("plan arena layer point count overflow"))?;
            for &[x, y, _] in p.points_nm {
                lmin[0] = lmin[0].min(x.0);
                lmin[1] = lmin[1].min(y.0);
                lmax[0] = lmax[0].max(x.0);
                lmax[1] = lmax[1].max(y.0);
            }
        }

        // Flush open page at layer boundary if adding this layer exceeds target
        // page size OR would force an otherwise narrow page into wide mode.
        if !self.pending_layers.is_empty() && layer_points > 0 {
            let combined_min = [
                self.pending_min[0].min(lmin[0]),
                self.pending_min[1].min(lmin[1]),
            ];
            let combined_max = [
                self.pending_max[0].max(lmax[0]),
                self.pending_max[1].max(lmax[1]),
            ];
            let combined_fits_i32 = fits_centered_i32(combined_min, combined_max);
            let pending_fits_i32 =
                self.pending_points == 0 || fits_centered_i32(self.pending_min, self.pending_max);
            if self.pending_points + layer_points > self.target_page_points
                || (pending_fits_i32 && !combined_fits_i32)
            {
                self.flush_page()?;
            }
        }

        let height_id = self.intern_height(height)?;
        if layer_points > 0 {
            self.pending_min[0] = self.pending_min[0].min(lmin[0]);
            self.pending_min[1] = self.pending_min[1].min(lmin[1]);
            self.pending_max[0] = self.pending_max[0].max(lmax[0]);
            self.pending_max[1] = self.pending_max[1].max(lmax[1]);
            self.pending_points += layer_points;
        }
        let owned_paths = paths
            .iter()
            .map(|p| PendingPath {
                points_nm: p.points_nm.to_vec(),
                nominal_width_nm: p.nominal_width_nm,
                per_edge_widths_nm: p.per_edge_widths_nm.map(|w| w.to_vec()),
                physical_z_nm: p.physical_z_nm,
                kind: p.kind,
                owner: p.owner,
                material_domain: p.material_domain,
                exposed: p.exposed,
                arcs: p.arcs.to_vec(),
                connectors: p.connectors.to_vec(),
                overhangs: p.overhangs.to_vec(),
                ams_slot: p.ams_slot,
            })
            .collect();
        self.pending_layers.push(PendingLayer {
            index,
            hatch_course,
            height_id,
            layer_z_nm: height.z_nm,
            paths: owned_paths,
        });
        Ok(())
    }

    fn flush_page(&mut self) -> Result<(), ManufacturingError> {
        if self.pending_layers.is_empty() {
            return Ok(());
        }
        let page_idx = u32::try_from(self.arena.pages.len())
            .map_err(|_| resource("plan arena page count overflow"))?;
        let layer_start = u32::try_from(self.arena.layers.len())
            .map_err(|_| resource("plan arena layer count overflow"))?;
        let layer_count = u32::try_from(self.pending_layers.len())
            .map_err(|_| resource("plan arena layer count overflow"))?;

        let (origin, narrow) = if self.pending_points == 0 {
            ([Nm::ZERO; 2], true)
        } else {
            let ox = self.pending_min[0] + ((self.pending_max[0] - self.pending_min[0]) / 2);
            let oy = self.pending_min[1] + ((self.pending_max[1] - self.pending_min[1]) / 2);
            (
                [Nm(ox), Nm(oy)],
                fits_centered_i32(self.pending_min, self.pending_max),
            )
        };

        let mut xy_narrow = if narrow {
            Vec::with_capacity(self.pending_points)
        } else {
            Vec::new()
        };
        let mut xy_wide = if narrow {
            Vec::new()
        } else {
            Vec::with_capacity(self.pending_points)
        };
        let mut z_nm = Vec::new();
        let mut width_nm = Vec::new();

        for layer in self.pending_layers.drain(..) {
            let path_start = u32::try_from(self.arena.paths.len())
                .map_err(|_| resource("plan arena path count overflow"))?;
            let path_count = u32::try_from(layer.paths.len())
                .map_err(|_| resource("plan arena path count overflow"))?;
            for path in layer.paths {
                let point_start = u32::try_from(if narrow {
                    xy_narrow.len()
                } else {
                    xy_wide.len()
                })
                .map_err(|_| resource("plan arena page point count overflow"))?;
                let point_count = u32::try_from(path.points_nm.len())
                    .map_err(|_| resource("plan arena path point count overflow"))?;

                let mut flags: u16 = 0;
                if path.exposed {
                    flags |= path_flags::EXPOSED;
                }
                if let Some(slot) = path.ams_slot {
                    if usize::from(slot) >= super::MAX_AMS_SLOTS {
                        return Err(invalid("plan arena ams_slot exceeds MAX_AMS_SLOTS"));
                    }
                    flags |= path_flags::HAS_AMS_SLOT
                        | (u16::from(slot & 0x0F) << path_flags::AMS_SLOT_SHIFT);
                }
                if path.points_nm.first() == path.points_nm.last() {
                    flags |= path_flags::CLOSED;
                }
                let varies_z = path.points_nm.iter().any(|p| p[2] != layer.layer_z_nm);
                let z_start = if varies_z {
                    flags |= path_flags::HAS_PER_POINT_Z;
                    let start = u32::try_from(z_nm.len())
                        .map_err(|_| resource("plan arena z column overflow"))?;
                    z_nm.extend(path.points_nm.iter().map(|p| p[2]));
                    start
                } else {
                    u32::MAX
                };
                let (width_start, nominal_width_nm) = if let Some(widths) = path.per_edge_widths_nm
                {
                    flags |= path_flags::HAS_PER_EDGE_WIDTH;
                    let start = u32::try_from(width_nm.len())
                        .map_err(|_| resource("plan arena width column overflow"))?;
                    width_nm.extend(widths);
                    (start, WidthNm::ZERO)
                } else {
                    (u32::MAX, path.nominal_width_nm)
                };

                if narrow {
                    for [x, y, _] in &path.points_nm {
                        xy_narrow.push([(x.0 - origin[0].0) as i32, (y.0 - origin[1].0) as i32]);
                    }
                } else {
                    for [x, y, _] in &path.points_nm {
                        xy_wide.push([x.0, y.0]);
                    }
                }

                let arc_start = u32::try_from(self.arena.arcs.len())
                    .map_err(|_| resource("plan arena arc count overflow"))?;
                let arc_count = u32::try_from(path.arcs.len())
                    .map_err(|_| resource("plan arena arc count overflow"))?;
                self.arena.arcs.extend(path.arcs);

                let connector_start = u32::try_from(self.arena.connectors.len())
                    .map_err(|_| resource("plan arena connector count overflow"))?;
                let connector_count = u32::try_from(path.connectors.len())
                    .map_err(|_| resource("plan arena connector count overflow"))?;
                self.arena.connectors.extend(path.connectors);

                let overhang_start = u32::try_from(self.arena.overhangs.len())
                    .map_err(|_| resource("plan arena overhang count overflow"))?;
                let overhang_count = u32::try_from(path.overhangs.len())
                    .map_err(|_| resource("plan arena overhang count overflow"))?;
                self.arena.overhangs.extend(path.overhangs);

                self.arena.paths.push(PlanPathRow {
                    page_idx,
                    point_start,
                    point_count,
                    z_start,
                    width_start,
                    nominal_width_nm,
                    physical_z_lower_nm: path.physical_z_nm[0],
                    physical_z_upper_nm: path.physical_z_nm[1],
                    kind: path.kind,
                    owner: path.owner,
                    material_domain: path.material_domain,
                    flags,
                    arc_start,
                    arc_count,
                    connector_start,
                    connector_count,
                    overhang_start,
                    overhang_count,
                });
            }
            self.arena.layers.push(PlanLayerRow {
                index: layer.index,
                hatch_course: layer.hatch_course,
                height_id: layer.height_id,
                path_start,
                path_count,
                page_idx,
            });
        }

        self.arena.pages.push(PointPage {
            origin,
            layer_start,
            layer_count,
            xy_narrow,
            xy_wide,
            z_nm,
            width_nm,
        });
        self.pending_points = 0;
        self.pending_min = [i64::MAX; 2];
        self.pending_max = [i64::MIN; 2];
        Ok(())
    }

    pub fn finish(mut self) -> Result<PlanArena, ManufacturingError> {
        self.flush_page()?;
        self.arena.validate()?;
        Ok(self.arena)
    }
}

fn fits_centered_i32(min: [i64; 2], max: [i64; 2]) -> bool {
    let ox = min[0] + ((max[0] - min[0]) / 2);
    let oy = min[1] + ((max[1] - min[1]) / 2);
    i32::try_from(min[0] - ox).is_ok()
        && i32::try_from(max[0] - ox).is_ok()
        && i32::try_from(min[1] - oy).is_ok()
        && i32::try_from(max[1] - oy).is_ok()
}

fn corrupt(msg: &str) -> ManufacturingError {
    ManufacturingError::new(ManufacturingErrorCode::CorruptArtifact, msg)
}

fn alloc_checked<T>(
    count: usize,
    elem_wire_bytes: usize,
    remaining_bytes: usize,
) -> Result<Vec<T>, ManufacturingError> {
    let needed = count
        .checked_mul(elem_wire_bytes)
        .ok_or_else(|| corrupt("plan arena element count overflow"))?;
    if needed > remaining_bytes {
        return Err(corrupt(
            "plan arena truncated before declared element count",
        ));
    }
    let mut vec = Vec::new();
    vec.try_reserve_exact(count)
        .map_err(|_| resource("plan arena allocation refused"))?;
    Ok(vec)
}

struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }
    fn remaining(&self) -> usize {
        self.bytes.len() - self.pos
    }
    fn read_slice(&mut self, len: usize) -> Result<&'a [u8], ManufacturingError> {
        let end = self
            .pos
            .checked_add(len)
            .filter(|&e| e <= self.bytes.len())
            .ok_or_else(|| corrupt("plan arena unexpected EOF"))?;
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }
    fn read_exact<const N: usize>(&mut self) -> Result<[u8; N], ManufacturingError> {
        let end = self
            .pos
            .checked_add(N)
            .filter(|&e| e <= self.bytes.len())
            .ok_or_else(|| corrupt("plan arena unexpected EOF"))?;
        let arr: [u8; N] = self.bytes[self.pos..end].try_into().unwrap();
        self.pos = end;
        Ok(arr)
    }
    fn read_u8(&mut self) -> Result<u8, ManufacturingError> {
        Ok(self.read_exact::<1>()?[0])
    }
    fn read_u16(&mut self) -> Result<u16, ManufacturingError> {
        Ok(u16::from_le_bytes(self.read_exact::<2>()?))
    }
    fn read_u32(&mut self) -> Result<u32, ManufacturingError> {
        Ok(u32::from_le_bytes(self.read_exact::<4>()?))
    }
    fn read_i64(&mut self) -> Result<i64, ManufacturingError> {
        Ok(i64::from_le_bytes(self.read_exact::<8>()?))
    }
    fn read_f64(&mut self) -> Result<f64, ManufacturingError> {
        Ok(f64::from_le_bytes(self.read_exact::<8>()?))
    }
}

fn write_u16(out: &mut Vec<u8>, v: u16) -> io::Result<()> {
    out.extend_from_slice(&v.to_le_bytes());
    Ok(())
}
fn write_u32(out: &mut Vec<u8>, v: u32) -> io::Result<()> {
    out.extend_from_slice(&v.to_le_bytes());
    Ok(())
}
fn write_i32(out: &mut Vec<u8>, v: i32) -> io::Result<()> {
    out.extend_from_slice(&v.to_le_bytes());
    Ok(())
}
fn write_i64(out: &mut Vec<u8>, v: i64) -> io::Result<()> {
    out.extend_from_slice(&v.to_le_bytes());
    Ok(())
}

fn encode_kind(kind: DepositionKind) -> u8 {
    match kind {
        DepositionKind::Perimeter => 0,
        DepositionKind::SolidFill => 1,
        DepositionKind::BottomSkin => 2,
        DepositionKind::TopSkin => 3,
        DepositionKind::SparseFill => 4,
        DepositionKind::Bridge => 5,
        DepositionKind::Support => 6,
        DepositionKind::SupportInterface => 7,
        DepositionKind::SeparatorWall => 8,
        DepositionKind::Skirt => 9,
        DepositionKind::Brim => 10,
        DepositionKind::Ironing => 11,
    }
}

fn decode_kind(tag: u8) -> Result<DepositionKind, ManufacturingError> {
    match tag {
        0 => Ok(DepositionKind::Perimeter),
        1 => Ok(DepositionKind::SolidFill),
        2 => Ok(DepositionKind::BottomSkin),
        3 => Ok(DepositionKind::TopSkin),
        4 => Ok(DepositionKind::SparseFill),
        5 => Ok(DepositionKind::Bridge),
        6 => Ok(DepositionKind::Support),
        7 => Ok(DepositionKind::SupportInterface),
        8 => Ok(DepositionKind::SeparatorWall),
        9 => Ok(DepositionKind::Skirt),
        10 => Ok(DepositionKind::Brim),
        11 => Ok(DepositionKind::Ironing),
        _ => Err(corrupt("plan arena unknown DepositionKind tag")),
    }
}

fn encode_owner(owner: Option<DepositionOwner>) -> (u8, u8, u16) {
    match owner {
        None => (0, 0, 0),
        Some(DepositionOwner::Wall) => (1, 0, 0),
        Some(DepositionOwner::MandatorySkin { skin }) => (
            2,
            match skin {
                ProcessSkinKind::BottomSkin => 0,
                ProcessSkinKind::TopSkin => 1,
            },
            0,
        ),
        Some(DepositionOwner::Regional { region_index }) => (3, 0, region_index),
        Some(DepositionOwner::RegionalSkinBridge {
            region_index,
            skin,
            skin_first,
        }) => {
            let sub = match skin {
                ProcessSkinKind::BottomSkin => 0,
                ProcessSkinKind::TopSkin => 1,
            } | (u8::from(skin_first) << 1);
            (4, sub, region_index)
        }
    }
}

fn decode_owner(
    tag: u8,
    sub: u8,
    region_index: u16,
) -> Result<Option<DepositionOwner>, ManufacturingError> {
    let skin = |bit: u8| match bit {
        0 => Ok(ProcessSkinKind::BottomSkin),
        1 => Ok(ProcessSkinKind::TopSkin),
        _ => Err(corrupt("plan arena invalid ProcessSkinKind tag")),
    };
    match tag {
        0 if sub == 0 && region_index == 0 => Ok(None),
        1 if sub == 0 && region_index == 0 => Ok(Some(DepositionOwner::Wall)),
        2 if region_index == 0 => Ok(Some(DepositionOwner::MandatorySkin { skin: skin(sub)? })),
        3 if sub == 0 => Ok(Some(DepositionOwner::Regional { region_index })),
        4 if (sub & !0b11) == 0 => Ok(Some(DepositionOwner::RegionalSkinBridge {
            region_index,
            skin: skin(sub & 1)?,
            skin_first: (sub & 2) != 0,
        })),
        _ => Err(corrupt("plan arena invalid DepositionOwner tag")),
    }
}

fn encode_material_domain(domain: Option<MaterialDomainRef>) -> (u8, u16) {
    match domain {
        None => (0, 0),
        Some(d) => (
            match d.role {
                MaterialConstructionRole::Shell => 1,
                MaterialConstructionRole::Backing => 2,
                MaterialConstructionRole::Core => 3,
                MaterialConstructionRole::FunctionalRegion => 4,
                MaterialConstructionRole::FunctionalBase => 5,
            },
            d.construction_index,
        ),
    }
}

fn decode_material_domain(
    tag: u8,
    construction_index: u16,
) -> Result<Option<MaterialDomainRef>, ManufacturingError> {
    let role = match tag {
        0 if construction_index == 0 => return Ok(None),
        1 => MaterialConstructionRole::Shell,
        2 => MaterialConstructionRole::Backing,
        3 => MaterialConstructionRole::Core,
        4 => MaterialConstructionRole::FunctionalRegion,
        5 => MaterialConstructionRole::FunctionalBase,
        _ => return Err(corrupt("plan arena invalid MaterialConstructionRole tag")),
    };
    Ok(Some(MaterialDomainRef {
        construction_index,
        role,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layer_aligned_plan_arena_roundtrips_and_deduplicates_heights() {
        let mut builder = PlanArenaBuilder::new(8);
        let h0 = HeightEntry {
            z_nm: Nm(200_000),
            lower_z_nm: Nm(0),
            height_nm: DispNm(200_000),
            section_z_nm: Nm(100_000),
        };
        let h1 = HeightEntry {
            z_nm: Nm(400_000),
            lower_z_nm: Nm(200_000),
            height_nm: DispNm(200_000),
            section_z_nm: Nm(300_000),
        };

        let pts0 = [
            [Nm(10_000_000), Nm(10_000_000), Nm(200_000)],
            [Nm(20_000_000), Nm(10_000_000), Nm(200_000)],
            [Nm(20_000_000), Nm(20_000_000), Nm(200_000)],
            [Nm(10_000_000), Nm(10_000_000), Nm(200_000)],
        ];
        let pts1 = [
            [Nm(10_000_000), Nm(10_000_000), Nm(400_000)],
            [Nm(20_000_000), Nm(10_000_000), Nm(405_000)],
            [Nm(20_000_000), Nm(20_000_000), Nm(400_000)],
        ];
        let per_edge = [WidthNm(420_000), WidthNm(480_000)];
        let arcs = [ArcRun {
            first: 0,
            last: 2,
            center_mm: [15.0, 15.0],
            clockwise: true,
        }];
        let conns = [ConnectorRun { first: 0, last: 1 }];
        let ovh = [OverhangRun {
            first: 1,
            last: 2,
            band: 3,
        }];

        builder
            .push_layer(
                0,
                0,
                h0,
                &[ArenaPathInput {
                    points_nm: &pts0,
                    nominal_width_nm: WidthNm(450_000),
                    per_edge_widths_nm: None,
                    physical_z_nm: [Nm(0), Nm(200_000)],
                    kind: DepositionKind::Perimeter,
                    owner: Some(DepositionOwner::Wall),
                    material_domain: Some(MaterialDomainRef {
                        construction_index: 2,
                        role: MaterialConstructionRole::Shell,
                    }),
                    exposed: true,
                    arcs: &arcs,
                    connectors: &[],
                    overhangs: &ovh,
                    ams_slot: None,
                }],
            )
            .unwrap();
        // Second layer pushes page over target_page_points=8? 4+3=7 <= 8 so same page.
        builder
            .push_layer(
                1,
                1,
                h1,
                &[ArenaPathInput {
                    points_nm: &pts1,
                    nominal_width_nm: WidthNm::ZERO,
                    per_edge_widths_nm: Some(&per_edge),
                    physical_z_nm: [Nm(200_000), Nm(400_000)],
                    kind: DepositionKind::SolidFill,
                    owner: Some(DepositionOwner::MandatorySkin {
                        skin: ProcessSkinKind::TopSkin,
                    }),
                    material_domain: None,
                    exposed: false,
                    arcs: &[],
                    connectors: &conns,
                    overhangs: &[],
                    ams_slot: None,
                }],
            )
            .unwrap();
        // Third layer reuses h1 -> height table stays len 2, opens page 1 cleanly!
        builder
            .push_layer(
                2,
                2,
                h1,
                &[ArenaPathInput {
                    points_nm: &pts0,
                    nominal_width_nm: WidthNm(450_000),
                    per_edge_widths_nm: None,
                    physical_z_nm: [Nm(200_000), Nm(400_000)],
                    kind: DepositionKind::SparseFill,
                    owner: Some(DepositionOwner::Regional { region_index: 7 }),
                    material_domain: None,
                    exposed: false,
                    arcs: &[],
                    connectors: &[],
                    overhangs: &[],
                    ams_slot: None,
                }],
            )
            .unwrap();

        let arena = builder.finish().unwrap();
        assert_eq!(arena.heights.len(), 2);
        assert_eq!(arena.pages.len(), 2);
        assert!(!arena.pages[0].is_wide());
        assert_eq!(arena.pages[0].z_nm.len(), 3); // only pts1 varied from layer z!
        assert_eq!(arena.pages[0].width_nm.len(), 2); // only pts1 had per-edge widths!
        assert_eq!(arena.path_point_nm(0, &arena.paths[0], 1), pts0[1]);
        assert_eq!(arena.path_point_nm(1, &arena.paths[1], 1), pts1[1]);
        assert_eq!(
            arena.path_edge_width_nm(&arena.paths[1], 1),
            WidthNm(480_000)
        );

        let mut bytes = Vec::new();
        arena.encode(&mut bytes).unwrap();
        let decoded = PlanArena::decode(&mut bytes.as_slice(), 1024 * 1024).unwrap();
        assert_eq!(decoded, arena);

        // Negative tests: bit flip, truncation, bad revision.
        let mut tampered = bytes.clone();
        *tampered.last_mut().unwrap() ^= 0x01;
        assert_eq!(
            PlanArena::decode(&mut tampered.as_slice(), 1024 * 1024)
                .unwrap_err()
                .code,
            ManufacturingErrorCode::CorruptArtifact
        );

        let truncated = &bytes[..bytes.len() - 5];
        assert_eq!(
            PlanArena::decode(&mut &truncated[..], 1024 * 1024)
                .unwrap_err()
                .code,
            ManufacturingErrorCode::CorruptArtifact
        );

        let mut bad_rev = bytes.clone();
        bad_rev[4..8].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(
            PlanArena::decode(&mut bad_rev.as_slice(), 1024 * 1024)
                .unwrap_err()
                .code,
            ManufacturingErrorCode::InvalidSpecification
        );
    }
}
