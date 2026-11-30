// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

//! Bounded software-only manufacturing data. Profile declarations certify no machine.
use crate::process::ProcessDocument;
use crate::surface::{
    SurfaceImageContent, SurfaceOverlays, bounded_image_contents, validate_image_contents,
};
use crate::{geometry::*, project::*};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{borrow::Cow, collections::BTreeSet, sync::Arc};
use ts_rs::TS;

mod interior;
pub use interior::*;
mod cost;
pub use cost::*;
mod goals;
pub use goals::*;
mod alternative;
pub use alternative::*;
mod surface_inspection;
pub use surface_inspection::*;
mod replay;
mod replay_index;
pub use replay::*;
pub use replay_index::*;
mod job;
pub use job::*;
mod ams;
pub use ams::*;
mod face_rules;
pub use face_rules::*;
mod delivery;
pub use delivery::*;
mod lifecycle;
pub use lifecycle::*;
mod defaults;
pub use defaults::*;
mod material;
mod material_review;
pub use material_review::*;
mod process;
pub use material::*;
pub mod program_coordinates;
pub use process::*;
mod resolution;
pub use resolution::*;
mod columns;
pub use columns::encode_bundle;
pub mod plan_arena;
pub use plan_arena::{
    ArenaPathInput, CachedPlanArena, DEFAULT_TARGET_PAGE_POINTS, HeightEntry, PLAN_ARENA_MAGIC,
    PLAN_ARENA_REVISION, PlanArena, PlanArenaBuilder, PlanLayerRow, PlanPathRow, PointPage,
    path_flags,
};
pub mod region_arena;
pub use region_arena::RegionArena;
mod diaphragm;
mod web_roof;
pub use diaphragm::*;
pub use web_roof::*;
mod bands;
mod skin_fit_decode;

mod construction;
mod functional;
pub use construction::*;
pub use functional::*;
mod routing;
mod routing_index;
pub use routing::*;
pub use routing_index::*;

pub const MANUFACTURING_SCHEMA_VERSION: u32 = 11;
/// Exact serialized bundle, including plan, provenance and actual program.
/// A result may use half the retained/staged allowance, leaving room for
/// replacement without dropping the active result or its history first.
/// Raw bundle JSON. It is encoded straight into compressed frames and never
/// buffered whole; this bound stays below PTAC's 1 GiB object and SQLite's
/// ~1 GB blob ceilings.
pub const MAX_MANUFACTURING_BUNDLE_BYTES: u32 = 768 * 1024 * 1024;
/// Program bytes are independently bounded; a larger bundle is not permission
/// to emit more machine commands. Programs are held as compressed frames.
pub const MAX_MANUFACTURING_PROGRAM_BYTES: u32 = 512 * 1024 * 1024;
/// Core's live/history/staging allowance for held compressed bundle and
/// program frames. Planner/verifier working sets are host-admitted instead.
pub const MAX_MANUFACTURING_RETAINED_BYTES: u64 = 256 * 1024 * 1024;
/// Plan, summary, program and replay counts (layers, segments, travels,
/// process events, selections) are u32 fields: their width is the only fixed
/// count limit. The engine admits the bytes a job's counts imply against the
/// machine-derived manufacturing working set ([ADR009]), and decoding is
/// bounded by [`MAX_MANUFACTURING_BUNDLE_BYTES`].
///
/// [ADR009]: ../../../../docs/adr/009-resource-envelope-policy.md
pub const MAX_PLAN_COUNT: usize = u32::MAX as usize;
pub const MAX_MACHINE_COMPONENTS: u32 = 64;
/// Material profiles, catalogs and review requests travel whole in one
/// authenticated control frame, so the frame is their byte bound.
pub const MAX_PROFILE_JSON_BYTES: u32 = crate::MAX_CONTROL_BYTES;
/// An intent (with its printer specification) larger than one control frame
/// is staged through ByteStream, so only the u32 staged-transfer width bounds
/// the document; the engine byte-admits each staged transfer.
pub const MAX_INTENT_JSON_BYTES: u32 = u32::MAX;
pub const MAX_MANUFACTURING_ERROR_BYTES: usize = 2048;
pub const MAX_MANUFACTURING_LABEL_BYTES: usize = 256;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ManufacturingErrorCode {
    InvalidSpecification,
    UnsupportedCapability,
    UnsupportedGeometry,
    NativeKernelFailure,
    NativeConditioningFailure,
    NativeAnalysisIndeterminate,
    NativeSingularGeometry,
    NativeShapeErrorExceeded,
    ProgramCoordinateConditioningFailure,
    NoIntent,
    EmptyProject,
    StaleRevision,
    VerificationFailed,
    ResourceLimit,
    Cancelled,
    Io,
    CorruptArtifact,
    ReadOnly,
    Busy,
}
#[derive(Debug, Clone, Serialize, TS, PartialEq, Eq, thiserror::Error)]
#[error("{code:?}: {message}")]
#[serde(deny_unknown_fields)]
pub struct ManufacturingError {
    pub code: ManufacturingErrorCode,
    pub message: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawError {
    code: ManufacturingErrorCode,
    message: String,
}
impl<'de> Deserialize<'de> for ManufacturingError {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawError::deserialize(deserializer)?;
        if raw.message.len() > MAX_MANUFACTURING_ERROR_BYTES {
            return Err(serde::de::Error::custom(
                "manufacturing error exceeds byte limit",
            ));
        }
        Ok(Self {
            code: raw.code,
            message: raw.message,
        })
    }
}
impl ManufacturingError {
    pub fn new(code: ManufacturingErrorCode, message: impl AsRef<str>) -> Self {
        let message = message.as_ref();
        let mut end = message.len().min(MAX_MANUFACTURING_ERROR_BYTES);
        while !message.is_char_boundary(end) {
            end -= 1;
        }
        Self {
            code,
            message: message[..end].to_owned(),
        }
    }
}
fn invalid(message: &str) -> ManufacturingError {
    ManufacturingError::new(ManufacturingErrorCode::InvalidSpecification, message)
}
fn resource(message: &str) -> ManufacturingError {
    ManufacturingError::new(ManufacturingErrorCode::ResourceLimit, message)
}
fn label(value: &str) -> Result<(), ManufacturingError> {
    if value.trim().is_empty()
        || value.len() > MAX_MANUFACTURING_LABEL_BYTES
        || value.chars().any(char::is_control)
    {
        return Err(invalid(
            "identity/name must be nonempty, bounded and free of control characters",
        ));
    }
    Ok(())
}
fn positive(values: &[f64]) -> Result<(), ManufacturingError> {
    if values.iter().any(|v| !v.is_finite() || *v <= 0.0) {
        return Err(invalid(
            "manufacturing parameters must be finite and positive",
        ));
    }
    Ok(())
}
/// Count serialized bytes without allocating a second copy of native data.
fn json_bytes<T: Serialize>(value: &T, limit: usize) -> Result<usize, ManufacturingError> {
    struct Counter {
        bytes: usize,
        limit: usize,
    }
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let count = self
                .bytes
                .checked_add(bytes.len())
                .filter(|n| *n <= self.limit)
                .ok_or_else(|| {
                    std::io::Error::other(format!(
                        "JSON byte limit exceeded: limit={} observed_at_least={}",
                        self.limit,
                        self.bytes.saturating_add(bytes.len()),
                    ))
                })?;
            self.bytes = count;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter { bytes: 0, limit };
    serde_json::to_writer(&mut counter, value).map_err(|e| resource(&e.to_string()))?;
    Ok(counter.bytes)
}

fn bounded_vec<'de, D, T, const LIMIT: usize>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct Bounded<T, const N: usize>(std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>, const N: usize> serde::de::Visitor<'de> for Bounded<T, N> {
        type Value = Vec<T>;
        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(formatter, "an array with at most {N} elements")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<T>, A::Error> {
            let mut result = Vec::new();
            while result.len() < N {
                match seq.next_element()? {
                    Some(value) => result.push(value),
                    None => return Ok(result),
                }
            }
            if seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
                return Err(serde::de::Error::custom(
                    "manufacturing array resource limit exceeded",
                ));
            }
            Ok(result)
        }
    }
    deserializer.deserialize_seq(Bounded::<T, LIMIT>(std::marker::PhantomData))
}
fn components<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<MachineComponent>, D::Error> {
    bounded_vec::<D, _, { MAX_MACHINE_COMPONENTS as usize }>(d)
}
// One budget is owned by each admitted plan (or standalone layer/path), and
// explicitly borrowed by every nested seed before a point grows its vector.
// Per-edge widths have a separate cumulative allowance: they describe actual
// edges but must not halve the established point/segment budget.
// Skin fitting has its own unchanged witness-count and retained-byte allowance;
// every layer/domain seed borrows both before growing nested table capacity.
struct SegmentBudget {
    remaining_segments: u32,
    remaining_arcs: u32,
    remaining_connectors: u32,
    remaining_overhangs: u32,
    remaining_widths: u32,
    remaining_width_bytes: usize,
    remaining_skin_fits: u32,
    remaining_skin_fit_bytes: usize,
}
impl SegmentBudget {
    fn new() -> Self {
        Self {
            remaining_segments: u32::MAX,
            // Every run spans at least two edges.
            remaining_arcs: u32::MAX / 2,
            // Every connector run spans at least one edge between two roads.
            remaining_connectors: u32::MAX / 2,
            // Overhang runs are disjoint positive-length edge spans.
            remaining_overhangs: u32::MAX / 2,
            remaining_widths: u32::MAX,
            remaining_width_bytes: MAX_MANUFACTURING_BUNDLE_BYTES as usize,
            remaining_skin_fits: u32::MAX,
            remaining_skin_fit_bytes: MAX_MANUFACTURING_BUNDLE_BYTES as usize,
        }
    }
    fn charge_width_metadata(&mut self) -> Result<(), &'static str> {
        self.charge_width_bytes(std::mem::size_of::<Vec<f64>>())
    }
    fn admit_width(&mut self) -> Result<(), &'static str> {
        if self.remaining_widths == 0 {
            return Err("deposition width limit exceeded");
        }
        self.remaining_widths -= 1;
        Ok(())
    }
    fn charge_width_capacity(&mut self, entries: usize) -> Result<(), &'static str> {
        let bytes = entries
            .checked_mul(std::mem::size_of::<f64>())
            .ok_or("deposition width byte limit exceeded")?;
        self.charge_width_bytes(bytes)
    }
    fn charge_width_bytes(&mut self, bytes: usize) -> Result<(), &'static str> {
        self.remaining_width_bytes = self
            .remaining_width_bytes
            .checked_sub(bytes)
            .ok_or("deposition width byte limit exceeded")?;
        Ok(())
    }
    fn charge_skin_fit_bytes(&mut self, bytes: usize) -> Result<(), &'static str> {
        self.remaining_skin_fit_bytes = self
            .remaining_skin_fit_bytes
            .checked_sub(bytes)
            .ok_or("skin fitting metadata byte limit exceeded")?;
        Ok(())
    }
}

struct PointsSeed<'a>(&'a mut SegmentBudget);
impl<'de> serde::de::DeserializeSeed<'de> for PointsSeed<'_> {
    type Value = Vec<[f64; 3]>;
    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_seq(self)
    }
}
impl<'de> serde::de::Visitor<'de> for PointsSeed<'_> {
    type Value = Vec<[f64; 3]>;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("at least two points within the cumulative segment budget")
    }
    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut points = Vec::new();
        while let Some(point) = seq.next_element::<[f64; 3]>()? {
            if self.0.remaining_segments == 0 {
                return Err(serde::de::Error::custom(
                    "deposition segment limit exceeded",
                ));
            }
            if !points.is_empty() {
                self.0.remaining_segments -= 1;
            }
            points.push(point);
        }
        if points.len() < 2 {
            return Err(serde::de::Error::custom(
                "deposition path requires at least two points",
            ));
        }
        Ok(points)
    }
}

struct ArcsSeed<'a>(&'a mut SegmentBudget);
impl<'de> serde::de::DeserializeSeed<'de> for ArcsSeed<'_> {
    type Value = Vec<ArcRun>;
    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_seq(self)
    }
}
impl<'de> serde::de::Visitor<'de> for ArcsSeed<'_> {
    type Value = Vec<ArcRun>;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("arc runs within the cumulative arc budget")
    }
    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut arcs = Vec::new();
        while let Some(arc) = seq.next_element::<ArcRun>()? {
            if self.0.remaining_arcs == 0 {
                return Err(serde::de::Error::custom("arc run limit exceeded"));
            }
            self.0.remaining_arcs -= 1;
            arcs.push(arc);
        }
        Ok(arcs)
    }
}

struct ConnectorsSeed<'a>(&'a mut SegmentBudget);
impl<'de> serde::de::DeserializeSeed<'de> for ConnectorsSeed<'_> {
    type Value = Vec<ConnectorRun>;
    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_seq(self)
    }
}
impl<'de> serde::de::Visitor<'de> for ConnectorsSeed<'_> {
    type Value = Vec<ConnectorRun>;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("connector runs within the cumulative connector budget")
    }
    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut runs = Vec::new();
        while let Some(run) = seq.next_element::<ConnectorRun>()? {
            if self.0.remaining_connectors == 0 {
                return Err(serde::de::Error::custom("connector run limit exceeded"));
            }
            self.0.remaining_connectors -= 1;
            runs.push(run);
        }
        Ok(runs)
    }
}

struct OverhangsSeed<'a>(&'a mut SegmentBudget);
impl<'de> serde::de::DeserializeSeed<'de> for OverhangsSeed<'_> {
    type Value = Vec<OverhangRun>;
    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_seq(self)
    }
}
impl<'de> serde::de::Visitor<'de> for OverhangsSeed<'_> {
    type Value = Vec<OverhangRun>;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("overhang runs within the cumulative overhang budget")
    }
    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut runs = Vec::new();
        while let Some(run) = seq.next_element::<OverhangRun>()? {
            if self.0.remaining_overhangs == 0 {
                return Err(serde::de::Error::custom("overhang run limit exceeded"));
            }
            self.0.remaining_overhangs -= 1;
            runs.push(run);
        }
        Ok(runs)
    }
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum WidthKind {
    Constant,
    PerEdge,
}
#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum WidthField {
    Kind,
    WidthMm,
    WidthsMm,
}
struct WidthProfileSeed<'a>(&'a mut SegmentBudget);
impl<'de> serde::de::DeserializeSeed<'de> for WidthProfileSeed<'_> {
    type Value = WidthProfile;
    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_map(self)
    }
}
impl<'de> serde::de::Visitor<'de> for WidthProfileSeed<'_> {
    type Value = WidthProfile;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a constant or per-edge deposition width profile")
    }
    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut kind = None;
        let mut width_mm = None;
        let mut widths_mm = None;
        while let Some(field) = map.next_key::<WidthField>()? {
            match field {
                WidthField::Kind => {
                    if kind.is_some() {
                        return Err(serde::de::Error::duplicate_field("kind"));
                    }
                    kind = Some(map.next_value()?);
                }
                WidthField::WidthMm => {
                    if width_mm.is_some() {
                        return Err(serde::de::Error::duplicate_field("width_mm"));
                    }
                    width_mm = Some(map.next_value()?);
                }
                WidthField::WidthsMm => {
                    if widths_mm.is_some() {
                        return Err(serde::de::Error::duplicate_field("widths_mm"));
                    }
                    widths_mm = Some(map.next_value_seed(WidthsSeed(&mut *self.0))?);
                }
            }
        }
        let profile = match kind.ok_or_else(|| serde::de::Error::missing_field("kind"))? {
            WidthKind::Constant => {
                if widths_mm.is_some() {
                    return Err(serde::de::Error::unknown_field(
                        "widths_mm",
                        &["kind", "width_mm"],
                    ));
                }
                WidthProfile::Constant {
                    width_mm: width_mm
                        .ok_or_else(|| serde::de::Error::missing_field("width_mm"))?,
                }
            }
            WidthKind::PerEdge => {
                if width_mm.is_some() {
                    return Err(serde::de::Error::unknown_field(
                        "width_mm",
                        &["kind", "widths_mm"],
                    ));
                }
                WidthProfile::PerEdge {
                    widths_mm: widths_mm
                        .ok_or_else(|| serde::de::Error::missing_field("widths_mm"))?,
                }
            }
        };
        profile
            .validate_values()
            .map_err(serde::de::Error::custom)?;
        Ok(profile)
    }
}
struct WidthsSeed<'a>(&'a mut SegmentBudget);
impl<'de> serde::de::DeserializeSeed<'de> for WidthsSeed<'_> {
    type Value = Vec<f64>;
    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_seq(self)
    }
}
impl<'de> serde::de::Visitor<'de> for WidthsSeed<'_> {
    type Value = Vec<f64>;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("one width per actual edge within the cumulative width budget")
    }
    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        self.0
            .charge_width_metadata()
            .map_err(serde::de::Error::custom)?;
        let mut widths = Vec::new();
        while let Some(width) = seq.next_element::<f64>()? {
            if !width.is_finite() || width <= 0.0 {
                return Err(serde::de::Error::custom(
                    "deposition widths must be finite and positive",
                ));
            }
            self.0.admit_width().map_err(serde::de::Error::custom)?;
            if widths.len() == widths.capacity() {
                // Admit the current slot plus every remaining width entry, but
                // grow geometrically. The requested capacity is charged before
                // allocation, including any slack it creates.
                let allowed = match widths
                    .len()
                    .checked_add(1)
                    .and_then(|entries| entries.checked_add(self.0.remaining_widths as usize))
                {
                    Some(allowed) => allowed,
                    None => {
                        return Err(serde::de::Error::custom("deposition width limit exceeded"));
                    }
                };
                let headroom = allowed.saturating_sub(widths.capacity()).max(1);
                let additional = widths.capacity().max(4).min(headroom);
                self.0
                    .charge_width_capacity(additional)
                    .map_err(serde::de::Error::custom)?;
                widths.reserve_exact(additional);
            }
            widths.push(width);
        }
        Ok(widths)
    }
}

#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum PathField {
    Kind,
    Owner,
    Width,
    PhysicalZMm,
    MaterialDomain,
    PointsMm,
    Arcs,
    Exposed,
    Connectors,
    Overhangs,
    AmsSlot,
}
struct PathSeed<'a>(&'a mut SegmentBudget);
impl<'de> serde::de::DeserializeSeed<'de> for PathSeed<'_> {
    type Value = DepositionPath;
    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_struct(
            "DepositionPath",
            &[
                "kind",
                "owner",
                "width",
                "physical_z_mm",
                "material_domain",
                "points_mm",
                "arcs",
                "exposed",
                "connectors",
                "overhangs",
                "ams_slot",
            ],
            self,
        )
    }
}
impl<'de> serde::de::Visitor<'de> for PathSeed<'_> {
    type Value = DepositionPath;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a deposition path")
    }
    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut material_domain = None;
        let mut kind = None;
        let mut owner = None;
        let mut width = None;
        let mut physical_z_mm = None;
        let mut points_mm = None;
        let mut arcs = None;
        let mut exposed = None;
        let mut connectors = None;
        let mut overhangs = None;
        let mut ams_slot = None;
        while let Some(field) = map.next_key::<PathField>()? {
            match field {
                PathField::MaterialDomain => {
                    if material_domain.is_some() {
                        return Err(serde::de::Error::duplicate_field("material_domain"));
                    }
                    material_domain = Some(map.next_value()?);
                }
                PathField::Kind => {
                    if kind.is_some() {
                        return Err(serde::de::Error::duplicate_field("kind"));
                    }
                    kind = Some(map.next_value()?);
                }
                PathField::Owner => {
                    if owner.is_some() {
                        return Err(serde::de::Error::duplicate_field("owner"));
                    }
                    owner = Some(map.next_value()?);
                }
                PathField::Width => {
                    if width.is_some() {
                        return Err(serde::de::Error::duplicate_field("width"));
                    }
                    width = Some(map.next_value_seed(WidthProfileSeed(&mut *self.0))?);
                }
                PathField::PhysicalZMm => {
                    if physical_z_mm.is_some() {
                        return Err(serde::de::Error::duplicate_field("physical_z_mm"));
                    }
                    physical_z_mm = Some(map.next_value()?);
                }
                PathField::PointsMm => {
                    if points_mm.is_some() {
                        return Err(serde::de::Error::duplicate_field("points_mm"));
                    }
                    points_mm = Some(map.next_value_seed(PointsSeed(&mut *self.0))?);
                }
                PathField::Arcs => {
                    if arcs.is_some() {
                        return Err(serde::de::Error::duplicate_field("arcs"));
                    }
                    arcs = Some(map.next_value_seed(ArcsSeed(&mut *self.0))?);
                }
                PathField::Exposed => {
                    if exposed.is_some() {
                        return Err(serde::de::Error::duplicate_field("exposed"));
                    }
                    exposed = Some(map.next_value()?);
                }
                PathField::Connectors => {
                    if connectors.is_some() {
                        return Err(serde::de::Error::duplicate_field("connectors"));
                    }
                    connectors = Some(map.next_value_seed(ConnectorsSeed(&mut *self.0))?);
                }
                PathField::Overhangs => {
                    if overhangs.is_some() {
                        return Err(serde::de::Error::duplicate_field("overhangs"));
                    }
                    overhangs = Some(map.next_value_seed(OverhangsSeed(&mut *self.0))?);
                }
                PathField::AmsSlot => {
                    if ams_slot.is_some() {
                        return Err(serde::de::Error::duplicate_field("ams_slot"));
                    }
                    ams_slot = Some(map.next_value()?);
                }
            }
        }
        let path = DepositionPath {
            material_domain: material_domain
                .ok_or_else(|| serde::de::Error::missing_field("material_domain"))?,
            kind: kind.ok_or_else(|| serde::de::Error::missing_field("kind"))?,
            owner: owner.ok_or_else(|| serde::de::Error::missing_field("owner"))?,
            width: width.ok_or_else(|| serde::de::Error::missing_field("width"))?,
            physical_z_mm: physical_z_mm
                .ok_or_else(|| serde::de::Error::missing_field("physical_z_mm"))?,
            points_mm: points_mm.ok_or_else(|| serde::de::Error::missing_field("points_mm"))?,
            // An omitted list is an empty one: the path has no arc runs.
            arcs: arcs.unwrap_or_default(),
            // Omitted, like arcs, when false: an inner, covered or non-surface path.
            exposed: exposed.unwrap_or_default(),
            // Omitted when empty: the path is one road.
            connectors: connectors.unwrap_or_default(),
            // Omitted when empty: no edges overhang the previous layer.
            overhangs: overhangs.unwrap_or_default(),
            // Omitted when primary slot 0 or non-AMS.
            ams_slot: ams_slot.flatten(),
        };
        path.validate_owner().map_err(serde::de::Error::custom)?;
        Ok(path)
    }
}

struct PathsSeed<'a>(&'a mut SegmentBudget);
impl<'de> serde::de::DeserializeSeed<'de> for PathsSeed<'_> {
    type Value = Vec<DepositionPath>;
    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_seq(self)
    }
}
impl<'de> serde::de::Visitor<'de> for PathsSeed<'_> {
    type Value = Vec<DepositionPath>;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a bounded array of deposition paths")
    }
    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut paths = Vec::new();
        while paths.len() < MAX_PLAN_COUNT {
            match seq.next_element_seed(PathSeed(&mut *self.0))? {
                Some(path) => paths.push(path),
                None => return Ok(paths),
            }
        }
        if seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
            return Err(serde::de::Error::custom("deposition path limit exceeded"));
        }
        Ok(paths)
    }
}

#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum LayerField {
    Index,
    HatchCourse,
    ZMm,
    LowerZMm,
    HeightMm,
    SectionZMm,
    Paths,
    RegionCoverage,
    SkinCommandFits,
}
struct LayerSeed<'a>(&'a mut SegmentBudget);
impl<'de> serde::de::DeserializeSeed<'de> for LayerSeed<'_> {
    type Value = PrintLayer;
    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_struct(
            "PrintLayer",
            &[
                "index",
                "hatch_course",
                "z_mm",
                "lower_z_mm",
                "height_mm",
                "section_z_mm",
                "paths",
                "region_coverage",
                "skin_command_fits",
            ],
            self,
        )
    }
}
impl<'de> serde::de::Visitor<'de> for LayerSeed<'_> {
    type Value = PrintLayer;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a print layer")
    }
    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut index = None;
        let mut hatch_course = None;
        let mut z_mm = None;
        let mut lower_z_mm = None;
        let mut height_mm = None;
        let mut section_z_mm = None;
        let mut paths = None;
        let mut region_coverage = None;
        let mut skin_command_fits = None;
        while let Some(field) = map.next_key::<LayerField>()? {
            match field {
                LayerField::Index => {
                    if index.is_some() {
                        return Err(serde::de::Error::duplicate_field("index"));
                    }
                    index = Some(map.next_value()?);
                }
                LayerField::HatchCourse => {
                    if hatch_course.is_some() {
                        return Err(serde::de::Error::duplicate_field("hatch_course"));
                    }
                    hatch_course = Some(map.next_value()?);
                }
                LayerField::ZMm => {
                    if z_mm.is_some() {
                        return Err(serde::de::Error::duplicate_field("z_mm"));
                    }
                    z_mm = Some(map.next_value()?);
                }
                LayerField::LowerZMm => {
                    if lower_z_mm.is_some() {
                        return Err(serde::de::Error::duplicate_field("lower_z_mm"));
                    }
                    lower_z_mm = Some(map.next_value()?);
                }
                LayerField::HeightMm => {
                    if height_mm.is_some() {
                        return Err(serde::de::Error::duplicate_field("height_mm"));
                    }
                    height_mm = Some(map.next_value()?);
                }
                LayerField::SectionZMm => {
                    if section_z_mm.is_some() {
                        return Err(serde::de::Error::duplicate_field("section_z_mm"));
                    }
                    section_z_mm = Some(map.next_value()?);
                }
                LayerField::Paths => {
                    if paths.is_some() {
                        return Err(serde::de::Error::duplicate_field("paths"));
                    }
                    paths = Some(map.next_value_seed(PathsSeed(&mut *self.0))?);
                }
                LayerField::RegionCoverage => {
                    if region_coverage.is_some() {
                        return Err(serde::de::Error::duplicate_field("region_coverage"));
                    }
                    region_coverage = Some(map.next_value()?);
                }
                LayerField::SkinCommandFits => {
                    if skin_command_fits.is_some() {
                        return Err(serde::de::Error::duplicate_field("skin_command_fits"));
                    }
                    skin_command_fits = Some(
                        map.next_value_seed(diaphragm::SkinCommandFitDomainsSeed(&mut *self.0))?,
                    );
                }
            }
        }
        Ok(PrintLayer {
            index: index.ok_or_else(|| serde::de::Error::missing_field("index"))?,
            hatch_course: hatch_course
                .ok_or_else(|| serde::de::Error::missing_field("hatch_course"))?,
            z_mm: z_mm.ok_or_else(|| serde::de::Error::missing_field("z_mm"))?,
            lower_z_mm: lower_z_mm.ok_or_else(|| serde::de::Error::missing_field("lower_z_mm"))?,
            height_mm: height_mm.ok_or_else(|| serde::de::Error::missing_field("height_mm"))?,
            section_z_mm: section_z_mm
                .ok_or_else(|| serde::de::Error::missing_field("section_z_mm"))?,
            paths: paths.ok_or_else(|| serde::de::Error::missing_field("paths"))?,
            region_coverage: region_coverage
                .ok_or_else(|| serde::de::Error::missing_field("region_coverage"))?,
            skin_command_fits: skin_command_fits
                .ok_or_else(|| serde::de::Error::missing_field("skin_command_fits"))?,
        })
    }
}

struct LayersSeed<'a>(&'a mut SegmentBudget);
impl<'de> serde::de::DeserializeSeed<'de> for LayersSeed<'_> {
    type Value = Vec<PrintLayer>;
    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_seq(self)
    }
}
impl<'de> serde::de::Visitor<'de> for LayersSeed<'_> {
    type Value = Vec<PrintLayer>;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a bounded array of print layers")
    }
    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut layers = Vec::new();
        while layers.len() < MAX_PLAN_COUNT {
            match seq.next_element_seed(LayerSeed(&mut *self.0))? {
                Some(layer) => layers.push(layer),
                None => return Ok(layers),
            }
        }
        if seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
            return Err(serde::de::Error::custom("print layer limit exceeded"));
        }
        Ok(layers)
    }
}

fn paths<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<DepositionPath>, D::Error> {
    serde::de::DeserializeSeed::deserialize(PathsSeed(&mut SegmentBudget::new()), d)
}
fn layers<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<PrintLayer>, D::Error> {
    serde::de::DeserializeSeed::deserialize(LayersSeed(&mut SegmentBudget::new()), d)
}
fn definitions<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<StoredDefinition>, D::Error> {
    bounded_vec::<D, _, { MAX_DEFINITIONS as usize }>(d)
}
fn occurrences<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<OccurrenceRecord>, D::Error> {
    bounded_vec::<D, _, { MAX_OCCURRENCES as usize }>(d)
}
fn descriptions<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    bounded_vec::<D, _, 64>(d)
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PrinterCoordinateFrame {
    RightHandedMillimetres,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MotionSpace {
    CartesianXyz,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OutputDialect {
    CartesianAbsoluteGcodeV1,
    /// Generic Marlin 2 firmware.
    Marlin2SingleExtruderGcodeV1,
    Marlin2FixedDualGcodeV1,
    /// Prusa Buddy firmware (Marlin-derived, Prusa printer/MBL commands).
    PrusaMarlinSingleExtruderGcodeV1,
    /// Klipper G-code (Marlin-flavoured moves, Klipper extended commands).
    KlipperSingleExtruderGcodeV1,
    /// Bambu Lab firmware: emits Bambu-flavoured G-code and packages a verified
    /// `.gcode.3mf` delivery archive for SD card or LAN FTPS + MQTTS submission.
    BambuLabGcode3mfV1,
}
impl OutputDialect {
    /// G-code command emitted for a declared layer pause or manual filament
    /// swap in this dialect, or `None` when the dialect does not support
    /// single-extruder pause semantics.
    pub fn layer_pause_gcode(self, kind: LayerPauseKind) -> Option<&'static str> {
        match (self, kind) {
            (Self::Marlin2SingleExtruderGcodeV1, LayerPauseKind::Pause) => Some("M0"),
            (Self::PrusaMarlinSingleExtruderGcodeV1, LayerPauseKind::Pause) => Some("M601"),
            (Self::KlipperSingleExtruderGcodeV1, LayerPauseKind::Pause) => Some("PAUSE"),
            (
                Self::Marlin2SingleExtruderGcodeV1
                | Self::PrusaMarlinSingleExtruderGcodeV1
                | Self::KlipperSingleExtruderGcodeV1,
                LayerPauseKind::FilamentChange,
            ) => Some("M600"),
            (Self::BambuLabGcode3mfV1, LayerPauseKind::Pause | LayerPauseKind::FilamentChange) => {
                Some("M400 U1")
            }
            (Self::CartesianAbsoluteGcodeV1 | Self::Marlin2FixedDualGcodeV1, _) => None,
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PrinterCapabilities {
    pub motion_space: MotionSpace,
    pub extruders: u32,
    pub output_dialect: OutputDialect,
    pub generated_supports: bool,
    /// The firmware interpolates XY circular moves (G2/G3 with I/J centers).
    /// Planned arc runs are emitted as arcs only for such a printer.
    pub arc_moves: bool,
}
impl PrinterCapabilities {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        let expected = if self.output_dialect == OutputDialect::Marlin2FixedDualGcodeV1 {
            2
        } else {
            1
        };
        if self.extruders != expected {
            return Err(ManufacturingError::new(
                ManufacturingErrorCode::UnsupportedCapability,
                "extruder count must match the selected explicit output dialect",
            ));
        }
        if self.arc_moves && self.output_dialect == OutputDialect::Marlin2FixedDualGcodeV1 {
            return Err(ManufacturingError::new(
                ManufacturingErrorCode::UnsupportedCapability,
                "arc moves are not available in the fixed-dual dialect",
            ));
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MachineComponentRole {
    Bed,
    Toolhead,
    Fixture,
}
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MachineComponentShape {
    Box { bounds_mm: AabbMm },
    Cylinder { radius_mm: f64, height_mm: f64 },
}
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct MachineComponent {
    pub id: String,
    pub role: MachineComponentRole,
    pub pose: RigidPoseMm,
    pub shape: MachineComponentShape,
}
impl MachineComponent {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        label(&self.id)?;
        self.pose.validate().map_err(|e| invalid(&e.message))?;
        match &self.shape {
            MachineComponentShape::Box { bounds_mm } => {
                bounds_mm.validate().map_err(|e| invalid(&e.message))?;
                if (0..3).any(|i| {
                    bounds_mm.min[i] >= bounds_mm.max[i]
                        || !(bounds_mm.max[i] - bounds_mm.min[i]).is_finite()
                }) {
                    return Err(invalid(
                        "component box must have finite positive dimensions",
                    ));
                }
            }
            MachineComponentShape::Cylinder {
                radius_mm,
                height_mm,
            } => positive(&[*radius_mm, *height_mm])?,
        }
        Ok(())
    }
}
/// A rectangular bed region where deposited material must stay at or below
/// `max_material_z_mm`: the bed surface (envelope minimum Z) for a no-print
/// region, or a lower ceiling than the envelope top. A machine fact (for
/// example the toolhead's cutter path over the bed's front-left corner on
/// Bambu Lab P1/X1 printers), not a toolhead collision model: travel may
/// cross it. A bead is inside when its capsule (half its width around the
/// commanded segment) overlaps the open rectangle and its top Z exceeds the
/// ceiling; touching the boundary is outside.
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct BedExclusion {
    pub id: String,
    pub min_xy_mm: [f64; 2],
    pub max_xy_mm: [f64; 2],
    pub max_material_z_mm: f64,
}
impl BedExclusion {
    pub fn validate(&self, envelope: &AabbMm) -> Result<(), ManufacturingError> {
        label(&self.id)?;
        if (0..2).any(|a| {
            !self.min_xy_mm[a].is_finite()
                || !self.max_xy_mm[a].is_finite()
                || self.min_xy_mm[a] >= self.max_xy_mm[a]
                || self.max_xy_mm[a] <= envelope.min[a]
                || self.min_xy_mm[a] >= envelope.max[a]
        }) || !self.max_material_z_mm.is_finite()
            || self.max_material_z_mm < envelope.min[2]
            || self.max_material_z_mm >= envelope.max[2]
        {
            return Err(invalid(
                "bed exclusion must be a positive rectangle on the bed with a ceiling below the envelope top",
            ));
        }
        Ok(())
    }
    /// Whether a bead along `a`→`b` (XY) of half-width `radius` whose top is
    /// at `top_z` stays out of this region (touching is out).
    pub fn admits_bead(&self, a: [f64; 2], b: [f64; 2], radius: f64, top_z: f64) -> bool {
        top_z <= self.max_material_z_mm
            || segment_rectangle_distance(a, b, self.min_xy_mm, self.max_xy_mm) >= radius
    }
    /// Whether material with these XY bounds and top stays out of this region.
    pub fn admits_bounds(&self, min: [f64; 2], max: [f64; 2], top_z: f64) -> bool {
        top_z <= self.max_material_z_mm
            || (0..2).any(|a| min[a] >= self.max_xy_mm[a] || max[a] <= self.min_xy_mm[a])
    }
}
/// Euclidean distance between segment `a`→`b` and a closed axis-aligned
/// rectangle (zero when they meet).
fn segment_rectangle_distance(a: [f64; 2], b: [f64; 2], min: [f64; 2], max: [f64; 2]) -> f64 {
    let inside = |p: [f64; 2]| (0..2).all(|i| p[i] >= min[i] && p[i] <= max[i]);
    if inside(a) || inside(b) {
        return 0.0;
    }
    // Liang-Barsky clip: does the segment cross the rectangle?
    let (mut t0, mut t1) = (0.0_f64, 1.0_f64);
    let mut crosses = true;
    for i in 0..2 {
        let d = b[i] - a[i];
        if d == 0.0 {
            if a[i] < min[i] || a[i] > max[i] {
                crosses = false;
                break;
            }
        } else {
            let (u, v) = ((min[i] - a[i]) / d, (max[i] - a[i]) / d);
            t0 = t0.max(u.min(v));
            t1 = t1.min(u.max(v));
            if t0 > t1 {
                crosses = false;
                break;
            }
        }
    }
    if crosses {
        return 0.0;
    }
    let point_rect = |p: [f64; 2]| {
        let dx = (min[0] - p[0]).max(0.0).max(p[0] - max[0]);
        let dy = (min[1] - p[1]).max(0.0).max(p[1] - max[1]);
        dx.hypot(dy)
    };
    let point_segment = |p: [f64; 2]| {
        let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
        let len2 = dx * dx + dy * dy;
        let t = if len2 > 0.0 {
            (((p[0] - a[0]) * dx + (p[1] - a[1]) * dy) / len2).clamp(0.0, 1.0)
        } else {
            0.0
        };
        (a[0] + t * dx - p[0]).hypot(a[1] + t * dy - p[1])
    };
    [a, b]
        .into_iter()
        .map(point_rect)
        .chain(
            [min, [max[0], min[1]], max, [min[0], max[1]]]
                .into_iter()
                .map(point_segment),
        )
        .fold(f64::INFINITY, f64::min)
}
/// Declared software deposition envelope; not physical process qualification.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct DepositionLimits {
    pub min_bead_width_mm: f64,
    pub max_bead_width_mm: f64,
    pub min_bead_height_mm: f64,
    pub max_bead_height_mm: f64,
}
impl DepositionLimits {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        positive(&[
            self.min_bead_width_mm,
            self.max_bead_width_mm,
            self.min_bead_height_mm,
            self.max_bead_height_mm,
        ])?;
        if self.min_bead_width_mm > self.max_bead_width_mm
            || self.min_bead_height_mm > self.max_bead_height_mm
        {
            return Err(invalid("invalid deposition limits"));
        }
        Ok(())
    }
    pub fn admits(&self, width: f64, height: f64) -> bool {
        width.is_finite()
            && height.is_finite()
            && height <= width
            && width >= self.min_bead_width_mm
            && width <= self.max_bead_width_mm
            && height >= self.min_bead_height_mm - program_coordinates::LATTICE_ARITHMETIC_SLACK_MM
            && height <= self.max_bead_height_mm + program_coordinates::LATTICE_ARITHMETIC_SLACK_MM
    }
}

/// The smallest position change the machine realizes on each axis group, in
/// millimetres. It bounds which geometric differences can reach a print: two
/// heights closer than `z_mm` are one commanded height. A declaration until
/// measured; it does not establish positioning accuracy or repeatability.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct MotionResolution {
    pub xy_mm: f64,
    pub z_mm: f64,
}
/// Coarsest step a declared FDM motion resolution may claim.
pub const MAX_MOTION_RESOLUTION_MM: f64 = 0.05;
impl MotionResolution {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        // Finer than the program's XYZ6 lattice is not realizable by any
        // emitted command; coarser than MAX_MOTION_RESOLUTION_MM is not FDM.
        if [self.xy_mm, self.z_mm].iter().any(|v| {
            !v.is_finite()
                || *v < program_coordinates::XYZ6_QUANTUM_MM
                || *v > MAX_MOTION_RESOLUTION_MM
        }) {
            return Err(invalid(
                "motion resolution must lie between the 0.001 mm command lattice and 0.05 mm",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PrinterSpecification {
    pub schema_version: u32,
    pub id: String,
    pub revision: String,
    pub name: String,
    pub coordinate_frame: PrinterCoordinateFrame,
    pub build_envelope: AabbMm,
    #[serde(deserialize_with = "components")]
    pub components: Vec<MachineComponent>,
    pub capabilities: PrinterCapabilities,
    pub workflow: JobWorkflow,
    pub nozzle_diameter_mm: f64,
    pub motion_resolution: MotionResolution,
    pub deposition_limits: DepositionLimits,
    /// Ceiling for every extruding command (deposition, priming, waste).
    pub max_print_feed_mm_s: f64,
    /// Ceiling for non-extruding motion: travel, lifecycle moves, retraction.
    pub max_travel_feed_mm_s: f64,
    pub max_volumetric_flow_mm3_s: f64,
    /// Bed regions where material must stay below a lower ceiling (or off
    /// the bed entirely); layout, planning and verification each enforce them.
    pub bed_exclusions: Vec<BedExclusion>,
}
impl PrinterSpecification {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        if self.schema_version != MANUFACTURING_SCHEMA_VERSION {
            return Err(invalid("unsupported printer schema"));
        }
        label(&self.id)?;
        label(&self.revision)?;
        label(&self.name)?;
        self.build_envelope
            .validate()
            .map_err(|e| invalid(&e.message))?;
        if (0..3).any(|i| {
            self.build_envelope.min[i] >= self.build_envelope.max[i]
                || !(self.build_envelope.max[i] - self.build_envelope.min[i]).is_finite()
        }) {
            return Err(invalid(
                "build envelope must have finite positive dimensions",
            ));
        }
        positive(&[
            self.nozzle_diameter_mm,
            self.max_print_feed_mm_s,
            self.max_travel_feed_mm_s,
            self.max_volumetric_flow_mm3_s,
        ])?;
        self.motion_resolution.validate()?;
        self.deposition_limits.validate()?;
        self.admits_layer_limits(&self.deposition_limits)?;
        self.capabilities.validate()?;
        match (&self.workflow, self.capabilities.output_dialect) {
            (JobWorkflow::DiagnosticBodyOnly, OutputDialect::CartesianAbsoluteGcodeV1) => {}
            (JobWorkflow::CompleteMarlin { job }, dialect)
                if dialect.single_extruder_lifecycle() =>
            {
                job.validate(self)?
            }
            (JobWorkflow::FixedDualMarlin { job }, OutputDialect::Marlin2FixedDualGcodeV1) => {
                job.validate(self)?
            }
            _ => return Err(invalid("workflow and output dialect are incompatible")),
        }
        if self.components.len() > MAX_MACHINE_COMPONENTS as usize {
            return Err(resource("machine component limit exceeded"));
        }
        let mut ids = BTreeSet::new();
        for component in &self.components {
            component.validate()?;
            if !ids.insert(&component.id) {
                return Err(invalid("duplicate machine component identity"));
            }
        }
        let mut ids = BTreeSet::new();
        for exclusion in &self.bed_exclusions {
            exclusion.validate(&self.build_envelope)?;
            if !ids.insert(&exclusion.id) {
                return Err(invalid("duplicate bed exclusion identity"));
            }
        }
        // Fixed-dual waste lanes and carriage reservations do not model them.
        if matches!(self.workflow, JobWorkflow::FixedDualMarlin { .. })
            && !self.bed_exclusions.is_empty()
        {
            return Err(ManufacturingError::new(
                ManufacturingErrorCode::UnsupportedCapability,
                "the fixed-dual workflow does not admit bed exclusion regions",
            ));
        }
        // The prime line is planned machine material: it stays out of every
        // exclusion at the widest admitted bead.
        if let JobWorkflow::CompleteMarlin { job } = &self.workflow {
            let radius = 0.5 * self.deposition_limits.max_bead_width_mm;
            let top = job.prime_start_mm[2].max(job.prime_end_mm[2]);
            let (a, b) = (
                [job.prime_start_mm[0], job.prime_start_mm[1]],
                [job.prime_end_mm[0], job.prime_end_mm[1]],
            );
            if self
                .bed_exclusions
                .iter()
                .any(|x| !x.admits_bead(a, b, radius, top))
            {
                return Err(invalid("the prime line enters a bed exclusion region"));
            }
        }
        json_bytes(self, MAX_INTENT_JSON_BYTES as usize)?;
        Ok(())
    }
}
impl PrinterSpecification {
    /// ADR012: placed extents within one motion step of the build envelope are
    /// the same commanded position, so they are inside. The single containment
    /// rule for preflight, bed preparation and clients.
    pub fn envelope_admits(&self, placed: &AabbMm) -> bool {
        let step = |axis: usize| {
            if axis == 2 {
                self.motion_resolution.z_mm
            } else {
                self.motion_resolution.xy_mm
            }
        };
        (0..3).all(|axis| {
            placed.min[axis] >= self.build_envelope.min[axis] - step(axis)
                && placed.max[axis] <= self.build_envelope.max[axis] + step(axis)
        })
    }
}
impl PrinterSpecification {
    /// A machine cannot deposit a layer thinner than one Z step.
    pub fn admits_layer_limits(&self, limits: &DepositionLimits) -> Result<(), ManufacturingError> {
        if limits.min_bead_height_mm < self.motion_resolution.z_mm {
            return Err(invalid(
                "minimum bead height is finer than the printer's Z motion resolution",
            ));
        }
        Ok(())
    }
}
/// Closed-path start selection in the printer's build/machine XY frame.
#[derive(Debug, Clone, Copy, Serialize, TS, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SeamPolicy {
    Nearest,
    PreferredBuildDirection {
        xy: [f64; 2],
    },
    Distributed,
    /// Hide seams inside sharp reflex (concave) corners first, then sharp
    /// convex corners, falling back to back-facing (+Y) alignment on smooth
    /// curves with proximity ties for vertical continuity.
    AlignedCorner,
}
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum RawSeamPolicy {
    Nearest {},
    PreferredBuildDirection { xy: [f64; 2] },
    Distributed {},
    AlignedCorner {},
}
impl<'de> Deserialize<'de> for SeamPolicy {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = match RawSeamPolicy::deserialize(deserializer)? {
            RawSeamPolicy::Nearest {} => Self::Nearest,
            RawSeamPolicy::PreferredBuildDirection { xy } => Self::PreferredBuildDirection { xy },
            RawSeamPolicy::Distributed {} => Self::Distributed,
            RawSeamPolicy::AlignedCorner {} => Self::AlignedCorner,
        };
        value.validate().map_err(serde::de::Error::custom)?;
        Ok(value)
    }
}
impl SeamPolicy {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        if let Self::PreferredBuildDirection { xy } = self {
            let norm = xy[0].hypot(xy[1]);
            if !xy.iter().all(|value| value.is_finite())
                || !norm.is_finite()
                || (norm - 1.0).abs() > crate::geometry::POSE_NORM_TOLERANCE
            {
                return Err(invalid(
                    "preferred seam direction requires a finite unit build/machine XY vector",
                ));
            }
        }
        Ok(())
    }
}
/// Rectilinear deposition axes in the printer's build/machine XY frame.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RectilinearAxisPolicy {
    X,
    Y,
    #[serde(rename = "alternating_xy")]
    AlternatingXY,
    #[serde(rename = "alternating_yx")]
    AlternatingYX,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SparseInfillPolicy {
    Fine,
    /// Two orthogonal fine-cadence line families, each at half the requested
    /// nominal fraction. Walls, skins and solid regions retain their own axes.
    Grid,
    /// Periodic Gyroid contours at each physical printing height. Fraction sets
    /// nominal volumetric pitch; clipped roads retain their actual dose.
    Gyroid,
    /// Non-crossing parallel diagonal infill alternating 45° / 135° across
    /// courses with a quarter-pitch Z stagger. Zero same-layer nozzle crossings.
    CrossHatch,
    /// Roof-localized non-crossing sparse support grown beneath top skins;
    /// deep open cores remain empty for minimal print time and material.
    Lightning,
    /// Cathedral: lattice rooms printed as closed cell loops (two bonded beads
    /// per shared wall) with roof teeth grown from the walls under each roof.
    /// Density sets the room pitch; roof support adds material where needed.
    WebRoof {
        #[serde(deserialize_with = "required_option")]
        roof_spacing_mm: Option<f64>,
    },
    CombineEligible {
        max_height_mm: f64,
    },
}
impl SparseInfillPolicy {
    pub fn web_roof() -> Self {
        Self::WebRoof {
            roof_spacing_mm: None,
        }
    }
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        if let Self::WebRoof {
            roof_spacing_mm: Some(spacing),
        } = self
        {
            positive(&[*spacing])?;
        }
        if let Self::CombineEligible { max_height_mm } = self {
            positive(&[*max_height_mm])?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PlanarPrintRecipe {
    pub id: String,
    pub revision: String,
    pub material_id: String,
    pub material_revision: String,
    pub filament_diameter_mm: f64,
    pub layer_height_mm: f64,
    pub layer_height_policy: LayerHeightPolicy,
    pub bead_width_mm: f64,
    pub sparse_infill: SparseInfillPolicy,
    pub perimeter_count: u32,
    pub infill_fraction: f64,
    pub top_skin_thickness_mm: f64,
    pub bottom_skin_thickness_mm: f64,
    /// Uniform deposition speed when `role_speeds` is null; with role speeds,
    /// the material's cap on every deposition speed.
    pub print_speed_mm_s: f64,
    pub travel_speed_mm_s: f64,
    pub flow_multiplier: f64,
    pub process: ProcessPolicy,
    pub supports: SupportPolicy,
    pub seam_policy: SeamPolicy,
    pub rectilinear_axis: RectilinearAxisPolicy,
    pub top_skin_axis: RectilinearAxisPolicy,
    /// Per-role deposition speeds; null keeps the uniform `print_speed_mm_s`
    /// with the process first-layer/bridge speed factors. See
    /// [`speeds`] for the rule, including the flow and cooling slowdowns.
    #[serde(deserialize_with = "required_option")]
    pub role_speeds: Option<RoleSpeeds>,
    /// Height of the first layer above the bed; null schedules it like any
    /// other layer.
    #[serde(deserialize_with = "required_option")]
    pub first_layer_height_mm: Option<f64>,
    /// First-layer skirt; null prints none.
    #[serde(deserialize_with = "required_option")]
    pub skirt: Option<SkirtPolicy>,
    /// First-layer brim; null prints none.
    #[serde(deserialize_with = "required_option")]
    pub brim: Option<BrimPolicy>,
    /// Total lateral tolerance of each road class; see [`RoadTolerances`].
    pub road_tolerances: RoadTolerances,
    /// Job-level intent priority driving derived wall order, accelerations and
    /// construction defaults.
    pub priority: PrintPriority,
    /// Wall printing order within each layer's islands.
    pub wall_order: WallOrderPolicy,
    /// Per-role accelerations, mm/s²; null emits no `M204` acceleration updates.
    #[serde(deserialize_with = "required_option")]
    pub role_accelerations: Option<RoleAccelerations>,
    /// Exposed top-surface finishing policy (monotonic order, 1-wall top, ironing).
    pub top_surface: TopSurfacePolicy,
    /// Gradual Z-ramp / complementary-flow scarf seam for smooth closed outer walls.
    pub scarf_seam: ScarfSeamPolicy,
    /// Dimensional fit & thermal shrinkage compensation (elephant's foot, small
    /// vertical bores, XY/Z polymer shrinkage scale).
    pub compensation: DimensionalCompensation,
    /// Typed semantic manufacturing rules bound directly to BREP faces.
    #[serde(deserialize_with = "face_rules::deserialize_face_rules")]
    pub face_rules: Vec<SemanticFaceRule>,
    /// Scheduled mid-print pauses or manual filament swaps inserted at the start
    /// of specific layers (`layer_index >= 1`), strictly ascending and unique.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub layer_pauses: Vec<LayerPause>,
}

/// Maximum number of scheduled layer pauses or filament changes in one recipe.
pub const MAX_LAYER_PAUSES: usize = 64;

/// Maximum byte length of an optional ASCII display message attached to a layer pause.
pub const MAX_LAYER_PAUSE_MESSAGE_BYTES: usize = 64;

/// Kind of scheduled pause inserted before a layer's first motion.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum LayerPauseKind {
    /// Pause print for hardware insertion (magnets, nuts, bearings) or inspection.
    Pause,
    /// Pause print and invoke firmware filament-change routine (`M600` on
    /// Marlin/Prusa/Klipper; `M400 U1` on Bambu Lab).
    FilamentChange,
}

/// One scheduled pause or manual filament swap inserted right before `layer_index`'s
/// first motion (after layer `layer_index - 1` completes).
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LayerPause {
    /// 0-based layer index at which to pause (`>= 1`).
    pub layer_index: u32,
    pub kind: LayerPauseKind,
    /// Optional short printable ASCII display message emitted via `M117`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub message: Option<String>,
}

impl LayerPause {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        if self.layer_index == 0 {
            return Err(invalid(
                "layer pause layer_index must be >= 1 (cannot pause before layer 0)",
            ));
        }
        if let Some(msg) = &self.message
            && (msg.is_empty()
                || msg.len() > MAX_LAYER_PAUSE_MESSAGE_BYTES
                || msg.trim() != msg
                || !msg.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
                || msg.contains(';'))
        {
            return Err(invalid(
                "layer pause message must be 1..=64 trimmed printable ASCII characters without ';'",
            ));
        }
        Ok(())
    }
}

pub fn validate_layer_pauses(pauses: &[LayerPause]) -> Result<(), ManufacturingError> {
    if pauses.len() > MAX_LAYER_PAUSES {
        return Err(invalid(
            "at most 64 layer pauses may be declared per recipe",
        ));
    }
    let mut prev: Option<u32> = None;
    for pause in pauses {
        pause.validate()?;
        if let Some(p) = prev
            && pause.layer_index <= p
        {
            return Err(invalid(
                "layer pauses must have strictly ascending unique layer_index values",
            ));
        }
        prev = Some(pause.layer_index);
    }
    Ok(())
}

/// Dimensional fit & thermal shrinkage compensation applied to sliced material
/// sections before wall and infill construction.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct DimensionalCompensation {
    /// Inward inset of layer-0 outer boundaries (mm, 0.0..=0.5) to cancel
    /// first-layer build-plate squish ("elephant's foot"). Guarded against
    /// collapsing thin features.
    pub elephant_foot_mm: f64,
    /// Radial expansion of small interior vertical bores (mm, -0.5..=0.5) to
    /// cancel inward chord/thermal shrinkage on holes.
    pub hole_compensation_mm: f64,
    /// Maximum interior hole diameter (mm, 0.0..=50.0) receiving automatic
    /// `hole_compensation_mm` (0.0 applies to all interior holes).
    pub small_hole_max_diameter_mm: f64,
    /// Uniform XY polymer shrinkage scale compensation factor (0.98..=1.05;
    /// 1.0 = unscaled, e.g. 1.006 compensates 0.6% ABS/ASA XY shrinkage).
    pub xy_scale_factor: f64,
    /// Uniform Z polymer shrinkage scale compensation factor (0.98..=1.05;
    /// 1.0 = unscaled).
    pub z_scale_factor: f64,
}
impl Default for DimensionalCompensation {
    fn default() -> Self {
        Self {
            elephant_foot_mm: 0.0,
            hole_compensation_mm: 0.0,
            small_hole_max_diameter_mm: 12.0,
            xy_scale_factor: 1.0,
            z_scale_factor: 1.0,
        }
    }
}
impl DimensionalCompensation {
    pub fn is_identity(&self) -> bool {
        self.elephant_foot_mm == 0.0
            && self.hole_compensation_mm == 0.0
            && self.xy_scale_factor == 1.0
            && self.z_scale_factor == 1.0
    }
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        if !self.elephant_foot_mm.is_finite()
            || !(0.0..=0.5).contains(&self.elephant_foot_mm)
            || !self.hole_compensation_mm.is_finite()
            || !(-0.5..=0.5).contains(&self.hole_compensation_mm)
            || !self.small_hole_max_diameter_mm.is_finite()
            || !(0.0..=50.0).contains(&self.small_hole_max_diameter_mm)
            || !self.xy_scale_factor.is_finite()
            || !(0.98..=1.05).contains(&self.xy_scale_factor)
            || !self.z_scale_factor.is_finite()
            || !(0.98..=1.05).contains(&self.z_scale_factor)
        {
            return Err(invalid(
                "dimensional compensation requires elephant_foot_mm in [0, 0.5], hole_compensation_mm in [-0.5, 0.5], small_hole_max_diameter_mm in [0, 50], and xy/z scale factors in [0.98, 1.05]",
            ));
        }
        Ok(())
    }
}

/// Micro-extrusion nozzle-ironing pass over exposed top surfaces at 45°.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct IroningPolicy {
    /// Flow fraction relative to nominal layer cross-section (0.05..=0.25).
    pub flow_fraction: f64,
    /// Ironing feed rate, mm/s.
    pub speed_mm_s: f64,
    /// Spacing between parallel 45° ironing passes, mm (0.05..=0.50).
    pub spacing_mm: f64,
}
impl Default for IroningPolicy {
    fn default() -> Self {
        Self {
            flow_fraction: 0.10,
            speed_mm_s: 30.0,
            spacing_mm: 0.10,
        }
    }
}
impl IroningPolicy {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        if !self.flow_fraction.is_finite()
            || !(0.05..=0.25).contains(&self.flow_fraction)
            || !self.speed_mm_s.is_finite()
            || self.speed_mm_s <= 0.0
            || !self.spacing_mm.is_finite()
            || !(0.05..=0.50).contains(&self.spacing_mm)
        {
            return Err(invalid(
                "ironing requires flow_fraction in [0.05, 0.25], positive speed and spacing_mm in [0.05, 0.50]",
            ));
        }
        Ok(())
    }
}

/// Exposed top-surface finishing controls.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TopSurfacePolicy {
    /// Schedule exposed top-skin rows in strict monotonic normal-axis order so
    /// every exposed top surface shares one sheen direction around holes.
    pub monotonic: bool,
    /// Reduce exposed terminal top layers to a single perimeter wall so top
    /// fill runs cleanly to the edge with minimal wall-to-infill transition.
    pub one_wall_top: bool,
    /// Optional 45° nozzle-ironing pass over exposed top surfaces; null disables.
    #[serde(deserialize_with = "required_option")]
    pub ironing: Option<IroningPolicy>,
    /// Cap exposed outer-wall speed above layer 0 to the part's lower-quintile
    /// cooled outer-wall speed so gloss/sheen stays uniform across stepped layers.
    pub uniform_outer_sheen: bool,
}
impl TopSurfacePolicy {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        if let Some(ironing) = &self.ironing {
            ironing.validate()?;
        }
        Ok(())
    }
}

/// Gradual Z-ramp & complementary-flow scarf seam for smooth closed outer walls.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, TS, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ScarfSeamPolicy {
    #[default]
    Disabled,
    SmoothContours {
        /// Ramp length along the contour, mm (2.0..=30.0).
        length_mm: f64,
        /// Starting height fraction above layer floor at the seam point (0.05..=0.50).
        start_height_fraction: f64,
    },
}
impl ScarfSeamPolicy {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        match *self {
            Self::Disabled => Ok(()),
            Self::SmoothContours {
                length_mm,
                start_height_fraction,
            } => {
                if !length_mm.is_finite()
                    || !(2.0..=30.0).contains(&length_mm)
                    || !start_height_fraction.is_finite()
                    || !(0.05..=0.50).contains(&start_height_fraction)
                {
                    return Err(invalid(
                        "scarf seam requires length_mm in [2.0, 30.0] and start_height_fraction in [0.05, 0.50]",
                    ));
                }
                Ok(())
            }
        }
    }
}

/// Deterministic prefix ramp plan for one closed exposed outer wall with a scarf
/// seam. Both realization and the independent verifier compute this from the
/// stored path and policy; the verifier then checks every emitted Z/E byte
/// independently.
#[derive(Debug, Clone, PartialEq)]
pub struct ScarfRampPlan {
    /// Number of prefix edges `0..prefix_edges` ramped at start and overlapped
    /// with complementary flow at the end of the closed loop.
    pub prefix_edges: usize,
    /// Cumulative XY arc length at vertices `0..=prefix_edges`, mm.
    pub cumulative_xy_mm: Vec<f64>,
    /// Total XY length of the ramp (`cumulative_xy_mm[prefix_edges]`), mm.
    pub total_ramp_xy_mm: f64,
    /// Starting height fraction above `physical_z_mm[0]`.
    pub start_height_fraction: f64,
}
impl ScarfRampPlan {
    /// Target Z height fraction at vertex `vertex_idx` (`0..=prefix_edges`).
    pub fn vertex_height_fraction(&self, vertex_idx: usize) -> f64 {
        if vertex_idx >= self.prefix_edges || self.total_ramp_xy_mm <= 0.0 {
            1.0
        } else {
            let s = self.cumulative_xy_mm[vertex_idx] / self.total_ramp_xy_mm;
            self.start_height_fraction + (1.0 - self.start_height_fraction) * s
        }
    }
    /// Mean height fraction on ramp edge `edge_idx` (`0..prefix_edges`).
    /// The complementary overlap tail on the same edge uses `1.0 - ramp_edge_fraction`.
    pub fn ramp_edge_fraction(&self, edge_idx: usize) -> f64 {
        0.5 * (self.vertex_height_fraction(edge_idx) + self.vertex_height_fraction(edge_idx + 1))
    }
}

/// Compute the deterministic scarf ramp plan for `path` on `layer_index`, or
/// `None` when the path is not eligible for a scarf joint.
pub fn scarf_ramp_plan(
    policy: ScarfSeamPolicy,
    layer_index: u32,
    path: &DepositionPath,
) -> Option<ScarfRampPlan> {
    let ScarfSeamPolicy::SmoothContours {
        length_mm,
        start_height_fraction,
    } = policy
    else {
        return None;
    };
    if layer_index == 0
        || path.kind != DepositionKind::Perimeter
        || !path.exposed
        || path.owner != Some(DepositionOwner::Wall)
    {
        return None;
    }
    let pts = &path.points_mm;
    if pts.len() < 4 || pts.first() != pts.last() {
        return None;
    }
    let height = path.physical_z_mm[1] - path.physical_z_mm[0];
    if !height.is_finite() || height * start_height_fraction < 0.005 {
        return None;
    }
    let edge_count = pts.len() - 1;
    // Only scarf smooth contours: sharp corners already hide the seam naturally.
    let (ux, uy) = (
        pts[edge_count][0] - pts[edge_count - 1][0],
        pts[edge_count][1] - pts[edge_count - 1][1],
    );
    let (vx, vy) = (pts[1][0] - pts[0][0], pts[1][1] - pts[0][1]);
    let lu = ux.hypot(uy);
    let lv = vx.hypot(vy);
    if lu <= 1e-9 || lv <= 1e-9 {
        return None;
    }
    let cos_turn = ((ux * vx + uy * vy) / (lu * lv)).clamp(-1.0, 1.0);
    if cos_turn < 0.90 {
        return None;
    }
    let total_xy: f64 = pts
        .windows(2)
        .map(|w| (w[1][0] - w[0][0]).hypot(w[1][1] - w[0][1]))
        .sum();
    if total_xy < 2.0 * length_mm {
        return None;
    }
    let mut cumulative_xy_mm = vec![0.0];
    let mut prefix_edges = 0usize;
    let mut acc = 0.0;
    for i in 0..edge_count.saturating_sub(1) {
        if path.overhang_band(i) > 0 {
            return None;
        }
        let seg = (pts[i + 1][0] - pts[i][0]).hypot(pts[i + 1][1] - pts[i][1]);
        if seg <= 1e-9 {
            return None;
        }
        acc += seg;
        cumulative_xy_mm.push(acc);
        prefix_edges = i + 1;
        if acc >= length_mm {
            break;
        }
    }
    if prefix_edges == 0 || prefix_edges >= edge_count || acc <= 0.0 {
        return None;
    }
    Some(ScarfRampPlan {
        prefix_edges,
        cumulative_xy_mm,
        total_ramp_xy_mm: acc,
        start_height_fraction,
    })
}

/// Number of scarf overlap tail edges emitted for `path` (0 when not scarfed).
pub fn scarf_prefix_edge_count(
    policy: ScarfSeamPolicy,
    layer_index: u32,
    path: &DepositionPath,
) -> usize {
    scarf_ramp_plan(policy, layer_index, path).map_or(0, |plan| plan.prefix_edges)
}

/// Wall loop printing order within a layer.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WallOrderPolicy {
    /// Dynamic default: `InnerFirst` on overhangs and <=2 perimeters (and
    /// `Fast`/`Strength` priorities); `InnerOuterInner` on non-overhanging
    /// walls with >=3 perimeters under `Precision`/`Surface`/`Balanced`.
    #[default]
    Auto,
    /// Print inner perimeter loops before the exposed outer wall.
    InnerFirst,
    /// Print the exposed outer wall before inner perimeter loops (overhangs
    /// still anchor inner-first when needed).
    OuterFirst,
    /// Print an inner wall first, then the exposed outer wall, then remaining
    /// inner wall(s) for minimal infill telegraphing and tight outer accuracy.
    InnerOuterInner,
}

/// Commanded accelerations by deposition role and travel, mm/s².
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RoleAccelerations {
    pub first_layer_mm_s2: f64,
    pub outer_wall_mm_s2: f64,
    pub inner_wall_mm_s2: f64,
    pub sparse_infill_mm_s2: f64,
    pub solid_infill_mm_s2: f64,
    pub top_skin_mm_s2: f64,
    pub support_mm_s2: f64,
    pub bridge_mm_s2: f64,
    pub travel_mm_s2: f64,
}
impl RoleAccelerations {
    /// Derive physically sensible per-role accelerations from intent priority,
    /// machine kinematics and the printer's maximum acceleration envelope.
    pub fn derive(priority: PrintPriority, corexy: bool, max_accel_mm_s2: f64) -> Self {
        let max = max_accel_mm_s2.max(100.0);
        let floor = 100.0_f64.min(max);
        let fit = |target: f64| target.min(max).max(floor).round();
        let first = fit(f64::min(if corexy { 1000.0 } else { 500.0 }, 0.25 * max));
        let outer = fit(match priority {
            PrintPriority::Surface => f64::min(if corexy { 3000.0 } else { 1500.0 }, 0.35 * max),
            PrintPriority::Precision => f64::min(if corexy { 3500.0 } else { 1800.0 }, 0.40 * max),
            PrintPriority::Balanced => f64::min(if corexy { 5000.0 } else { 2500.0 }, 0.50 * max),
            PrintPriority::Strength => f64::min(if corexy { 4500.0 } else { 2200.0 }, 0.45 * max),
            PrintPriority::Fast => 0.75 * max,
        });
        let top = fit(match priority {
            PrintPriority::Surface => f64::min(if corexy { 2000.0 } else { 1200.0 }, 0.25 * max),
            PrintPriority::Fast => 0.65 * max,
            _ => f64::min(if corexy { 3000.0 } else { 1800.0 }, 0.35 * max),
        });
        let inner = fit(if priority == PrintPriority::Fast {
            0.85 * max
        } else {
            0.65 * max
        });
        let solid = fit(if priority == PrintPriority::Fast {
            0.85 * max
        } else {
            0.70 * max
        });
        let bridge = fit(f64::min(if corexy { 2500.0 } else { 1500.0 }, 0.35 * max));
        Self {
            first_layer_mm_s2: first,
            outer_wall_mm_s2: outer,
            inner_wall_mm_s2: inner,
            sparse_infill_mm_s2: fit(max),
            solid_infill_mm_s2: solid,
            top_skin_mm_s2: top,
            support_mm_s2: fit(0.75 * max),
            bridge_mm_s2: bridge,
            travel_mm_s2: fit(max),
        }
    }
    pub fn all(&self) -> [f64; 9] {
        [
            self.first_layer_mm_s2,
            self.outer_wall_mm_s2,
            self.inner_wall_mm_s2,
            self.sparse_infill_mm_s2,
            self.solid_infill_mm_s2,
            self.top_skin_mm_s2,
            self.support_mm_s2,
            self.bridge_mm_s2,
            self.travel_mm_s2,
        ]
    }
    pub fn for_role(&self, kind: DepositionKind, exposed: bool, layer: u32) -> f64 {
        let role = match kind {
            DepositionKind::Perimeter if exposed => self.outer_wall_mm_s2,
            DepositionKind::Perimeter | DepositionKind::SeparatorWall => self.inner_wall_mm_s2,
            DepositionKind::SparseFill => self.sparse_infill_mm_s2,
            DepositionKind::SolidFill | DepositionKind::BottomSkin => self.solid_infill_mm_s2,
            DepositionKind::TopSkin if exposed => self.top_skin_mm_s2,
            DepositionKind::TopSkin => self.solid_infill_mm_s2,
            DepositionKind::Bridge => self.bridge_mm_s2,
            DepositionKind::Support | DepositionKind::SupportInterface => self.support_mm_s2,
            DepositionKind::Skirt | DepositionKind::Brim => self.outer_wall_mm_s2,
            DepositionKind::Ironing => self.top_skin_mm_s2,
        };
        if layer == 0 {
            role.min(self.first_layer_mm_s2)
        } else {
            role
        }
    }
    pub fn validate(&self, max_acceleration_mm_s2: f64) -> Result<(), ManufacturingError> {
        positive(&self.all())?;
        if !max_acceleration_mm_s2.is_finite() || max_acceleration_mm_s2 <= 0.0 {
            return Err(invalid("printer maximum acceleration must be positive"));
        }
        if self.all().iter().any(|a| *a > max_acceleration_mm_s2) {
            return Err(invalid(
                "role accelerations must not exceed the printer maximum acceleration",
            ));
        }
        Ok(())
    }
}
/// Closed loops of recipe bead width around the convex outline of all
/// first-layer deposition (part, brim and support), printed before anything
/// else on the first layer. Single-tool jobs only.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SkirtPolicy {
    /// Loops printed at least.
    pub loops: u32,
    /// Clear gap between the nearest first-layer bead and the inner loop.
    pub distance_mm: f64,
    /// Further loops are added until the skirt deposits at least this length.
    pub minimum_length_mm: f64,
}
/// Where a brim is planned.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BrimPlacement {
    /// Around the outline of the whole first layer.
    Always,
    /// Only when some first-layer island stands tall on a narrow base: its
    /// part height is at least [`AUTOMATIC_BRIM_ASPECT`] times the narrower
    /// side of the bounds of its base (the island grown by the material
    /// above it within the bottom skin thickness). The brim then surrounds
    /// that island and every island within reach of it.
    NarrowTall,
    /// Circular mouse-ear brim tabs placed automatically at sharp (<= 105°)
    /// convex bed-contact corners (plus full brim on narrow/tall islands).
    AutoCorners,
}
/// Height over narrowest footprint extent from which [`BrimPlacement::NarrowTall`]
/// plans a brim.
pub const AUTOMATIC_BRIM_ASPECT: f64 = 3.0;
/// Closed loops of recipe bead width outside the outer outline of first-layer
/// islands (never inside their holes), the innermost attached to the part's
/// first layer. Single-tool jobs only.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct BrimPolicy {
    /// Brim width from the part's outline; loops at bead spacing fill it.
    pub width_mm: f64,
    /// Clear gap between the part's outline and the innermost brim bead,
    /// at most half a bead so the brim stays attached.
    pub separation_mm: f64,
    pub placement: BrimPlacement,
}
impl SkirtPolicy {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        if self.loops == 0
            || !self.distance_mm.is_finite()
            || self.distance_mm <= 0.0
            || !self.minimum_length_mm.is_finite()
            || self.minimum_length_mm < 0.0
        {
            return Err(invalid(
                "skirt requires at least one loop, a positive distance and a finite minimum length",
            ));
        }
        Ok(())
    }
}
impl BrimPolicy {
    pub fn validate(&self, bead_width_mm: f64) -> Result<(), ManufacturingError> {
        if !self.width_mm.is_finite()
            || self.width_mm < bead_width_mm
            || !self.separation_mm.is_finite()
            || self.separation_mm < 0.0
            || self.separation_mm > 0.5 * bead_width_mm
        {
            return Err(invalid(
                "brim requires a width of at least one bead and a separation of at most half a bead",
            ));
        }
        Ok(())
    }
}
/// Deposition speeds by role, mm/s. Travel stays `travel_speed_mm_s`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RoleSpeeds {
    /// Cap on first-layer walls.
    pub first_layer_mm_s: f64,
    /// Cap on every other first-layer deposition (infill, skin, support).
    pub first_layer_infill_mm_s: f64,
    pub outer_wall_mm_s: f64,
    pub inner_wall_mm_s: f64,
    pub sparse_infill_mm_s: f64,
    /// Solid infill and bottom skin.
    pub solid_infill_mm_s: f64,
    pub top_skin_mm_s: f64,
    /// Support and support interface.
    pub support_mm_s: f64,
    pub bridge_mm_s: f64,
}
impl RoleSpeeds {
    /// These speeds under a printer's print-feed cap, keeping their order:
    /// speeds up to half the cap stay as declared; faster ones are compressed
    /// linearly between half the cap and the cap, the fastest role landing on
    /// it. A slow-feed printer still prints outer walls slower than inner
    /// walls and top skin slower than solid infill, as the description says,
    /// instead of every fast role collapsing to the same cap.
    pub fn capped(&self, cap_mm_s: f64) -> Self {
        let fastest = self.all().into_iter().fold(0.0f64, f64::max);
        if fastest.is_nan() || cap_mm_s.is_nan() || fastest <= cap_mm_s || cap_mm_s <= 0.0 {
            return *self;
        }
        let knee = 0.5 * cap_mm_s;
        let fit = |s: f64| {
            if s <= knee {
                s
            } else {
                (knee + (s - knee) * (cap_mm_s - knee) / (fastest - knee)).min(cap_mm_s)
            }
        };
        Self {
            first_layer_mm_s: fit(self.first_layer_mm_s),
            first_layer_infill_mm_s: fit(self.first_layer_infill_mm_s),
            outer_wall_mm_s: fit(self.outer_wall_mm_s),
            inner_wall_mm_s: fit(self.inner_wall_mm_s),
            sparse_infill_mm_s: fit(self.sparse_infill_mm_s),
            solid_infill_mm_s: fit(self.solid_infill_mm_s),
            top_skin_mm_s: fit(self.top_skin_mm_s),
            support_mm_s: fit(self.support_mm_s),
            bridge_mm_s: fit(self.bridge_mm_s),
        }
    }
    pub fn all(&self) -> [f64; 9] {
        [
            self.first_layer_mm_s,
            self.first_layer_infill_mm_s,
            self.outer_wall_mm_s,
            self.inner_wall_mm_s,
            self.sparse_infill_mm_s,
            self.solid_infill_mm_s,
            self.top_skin_mm_s,
            self.support_mm_s,
            self.bridge_mm_s,
        ]
    }
    pub fn validate(&self, max_print_feed_mm_s: f64) -> Result<(), ManufacturingError> {
        positive(&self.all())?;
        if self.all().iter().any(|speed| {
            !(speed * 60.0).is_finite() || speed * 60.0 < 0.000001 || *speed > max_print_feed_mm_s
        }) {
            return Err(invalid(
                "role speeds must be representable and within the printer print feed",
            ));
        }
        Ok(())
    }
}
pub mod speeds;

/// ADR012 profile tolerance `ε_xy`: the one recorded bound on section
/// deviation from the true surface, never a per-recipe choice.
pub const PROFILE_TOLERANCE_MM: f64 = 0.01;
/// Cap on the Gyroid curve-to-segment sampling tolerance, below the sparse
/// road class ([`RoadTolerances::sparse_mm`]). It keeps today's 0.05 mm Gyroid
/// sampling while the FDM sparse class is 0.1 mm; RFC 11 slice 3 removes it
/// so Gyroid samples at the class itself. It never decides admission:
/// geometry already finer is left alone.
pub const GYROID_SAMPLING_TOLERANCE_MM: f64 = 0.05;
/// Longest continuous unanchored run of a curved sparse-infill road, in bead
/// widths, that prints without support. Support admission demands nothing
/// for a shorter run, and independent replay accepts it.
pub const MAX_SPARSE_UNSUPPORTED_RUN_WIDTHS: f64 = 3.0;
/// ADR012 support grid cell edge in XYZ6 units (1 nm): the one recorded
/// tolerance on which support demand, domain and clearance are rasterized,
/// always rounded to the safe side. Every plan records it.
pub const SUPPORT_GRID_CELL_XYZ6: u32 = 50_000;
/// [`SUPPORT_GRID_CELL_XYZ6`] in millimetres, correctly rounded.
pub const SUPPORT_GRID_CELL_MM: f64 = SUPPORT_GRID_CELL_XYZ6 as f64 / 1_000_000.0;
/// Total lateral tolerance of a printed road from its intended line, by road
/// class (brain RFC 11). Each value is the whole budget for that class:
/// section deviation (at most [`PROFILE_TOLERANCE_MM`]) plus any later
/// sampling or lowering. These are process parameters filled by the quality
/// preset for the process (the FDM presets today; finer processes such as
/// resin later), not FDM constants. Each is finite, positive and at most half
/// the bead width; no ordering between classes is required.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RoadTolerances {
    /// Exposed walls and exposed top skin: the external fitting surfaces.
    pub surface_mm: f64,
    /// Other walls, skins, bridges, solid fill and support interface.
    pub structure_mm: f64,
    /// Sparse infill.
    pub sparse_mm: f64,
    /// Bulk support, brim and skirt.
    pub support_mm: f64,
}
impl RoadTolerances {
    /// The FDM quality presets' classes: surface 0.01, structure 0.05,
    /// sparse 0.1, support 0.2 mm.
    pub const FDM: Self = Self {
        surface_mm: 0.01,
        structure_mm: 0.05,
        sparse_mm: 0.1,
        support_mm: 0.2,
    };
    pub fn all(&self) -> [f64; 4] {
        [
            self.surface_mm,
            self.structure_mm,
            self.sparse_mm,
            self.support_mm,
        ]
    }
    pub fn validate(&self, bead_width_mm: f64) -> Result<(), ManufacturingError> {
        if self
            .all()
            .iter()
            .any(|t| !t.is_finite() || *t <= 0.0 || *t > bead_width_mm / 2.0)
        {
            return Err(invalid(
                "road tolerances must be finite, positive and at most half the bead width",
            ));
        }
        Ok(())
    }
}
impl PlanarPrintRecipe {
    /// The native shape error this recipe requests: the recorded profile
    /// tolerance, at most a twentieth of the bead width (ADR012).
    pub fn native_shape_error_mm(&self) -> f64 {
        PROFILE_TOLERANCE_MM.min(self.bead_width_mm / 20.0)
    }
    /// Total lateral tolerance of a Gyroid sparse road from its implicit
    /// surface: the sparse class, capped at [`GYROID_SAMPLING_TOLERANCE_MM`].
    pub fn gyroid_road_tolerance_mm(&self) -> f64 {
        self.road_tolerances
            .sparse_mm
            .min(GYROID_SAMPLING_TOLERANCE_MM)
    }
    /// Captured process-derived automatic roof contact spacing, or an explicit
    /// tighter override. This does not establish actual bridge support.
    pub fn automatic_web_roof_spacing_mm(&self) -> f64 {
        self.process.max_bridge_span_mm * 0.75
    }
    pub fn web_roof_spacing_mm(&self) -> f64 {
        match self.sparse_infill {
            SparseInfillPolicy::WebRoof {
                roof_spacing_mm: Some(spacing),
            } => spacing,
            _ => self.automatic_web_roof_spacing_mm(),
        }
    }
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        label(&self.id)?;
        label(&self.revision)?;
        label(&self.material_id)?;
        label(&self.material_revision)?;
        self.process.validate()?;
        self.supports.validate()?;
        self.seam_policy.validate()?;
        self.sparse_infill.validate()?;
        self.top_surface.validate()?;
        self.scarf_seam.validate()?;
        self.compensation.validate()?;
        validate_face_rules(&self.face_rules)?;
        validate_layer_pauses(&self.layer_pauses)?;
        if matches!(self.sparse_infill, SparseInfillPolicy::WebRoof { .. })
            && (self.web_roof_spacing_mm() < self.bead_width_mm
                || self.web_roof_spacing_mm() > self.automatic_web_roof_spacing_mm())
        {
            return Err(invalid(
                "roof spacing must fit the bead width and 75% of the captured bridge span",
            ));
        }
        positive(&[
            self.filament_diameter_mm,
            self.layer_height_mm,
            self.bead_width_mm,
            self.print_speed_mm_s,
            self.travel_speed_mm_s,
            self.flow_multiplier,
            self.top_skin_thickness_mm,
            self.bottom_skin_thickness_mm,
        ])?;
        if !(1..=8).contains(&self.perimeter_count)
            || (self.layer_height_policy == LayerHeightPolicy::ProtectedMaximum
                && self.layer_height_mm > self.bead_width_mm)
        {
            return Err(invalid(
                "recipe requires 1..8 perimeters and layer height <= bead width",
            ));
        }
        validate_global_infill_fraction(self.infill_fraction)?;
        if let Some(skirt) = &self.skirt {
            skirt.validate()?;
        }
        if let Some(brim) = &self.brim {
            brim.validate(self.bead_width_mm)?;
        }
        self.road_tolerances.validate(self.bead_width_mm)?;
        if let Some(first) = self.first_layer_height_mm
            && (!first.is_finite()
                || first <= 0.0
                || first > self.bead_width_mm
                || (self.layer_height_policy == LayerHeightPolicy::ProtectedMaximum
                    && first > self.layer_height_mm))
        {
            return Err(invalid(
                "first layer height must be positive, at most the bead width and, under a protected maximum, at most the layer height",
            ));
        }
        Ok(())
    }
}

pub(crate) fn validate_global_infill_fraction(fraction: f64) -> Result<(), ManufacturingError> {
    if !fraction.is_finite() || !(0.0..=1.0).contains(&fraction) {
        return Err(invalid("infill fraction must be finite and in [0,1]"));
    }
    Ok(())
}
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ManufacturingIntent {
    #[serde(deserialize_with = "material::captured_hardware")]
    pub hardware: Option<Arc<crate::hardware::ProjectHardwareCapture>>,
    #[serde(deserialize_with = "material::captured_material_profile")]
    pub material_profile: Option<ResolvedMaterialProfile>,
    pub printer: PrinterSpecification,
    pub recipe: PlanarPrintRecipe,
}
impl ManufacturingIntent {
    pub fn effective_max_volumetric_flow_mm3_s(&self) -> f64 {
        self.material_profile
            .as_ref()
            .map_or(self.printer.max_volumetric_flow_mm3_s, |p| {
                self.printer
                    .max_volumetric_flow_mm3_s
                    .min(p.selection.profile.max_volumetric_flow_mm3_s)
            })
    }
    pub fn effective_deposition_limits(&self) -> DepositionLimits {
        let mut limits = self.printer.deposition_limits;
        if let Some(profile) = &self.material_profile {
            let material = profile.selection.profile.deposition_limits;
            limits.min_bead_width_mm = limits.min_bead_width_mm.max(material.min_bead_width_mm);
            limits.max_bead_width_mm = limits.max_bead_width_mm.min(material.max_bead_width_mm);
            limits.min_bead_height_mm = limits.min_bead_height_mm.max(material.min_bead_height_mm);
            limits.max_bead_height_mm = limits.max_bead_height_mm.min(material.max_bead_height_mm);
        }
        limits
    }
    pub fn admits_deposition(&self, width_mm: f64, height_mm: f64) -> bool {
        self.effective_deposition_limits()
            .admits(width_mm, height_mm)
    }
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        self.printer.validate()?;
        self.recipe.validate()?;
        if matches!(
            self.recipe.sparse_infill,
            SparseInfillPolicy::WebRoof { .. }
        ) && !(0.0 < self.recipe.infill_fraction && self.recipe.infill_fraction < 1.0)
        {
            return Err(invalid(
                "Cathedral infill needs a density above 0% and below 100%",
            ));
        }
        if let Some(hardware) = &self.hardware {
            hardware.validate_intent(self).map_err(|e| invalid(&e))?;
        }
        if let Some(profile) = &self.material_profile {
            profile.validate_for(self)?;
        }
        let p = &self.printer;
        let r = &self.recipe;
        r.process.validate_printer(p)?;
        if let JobWorkflow::CompleteMarlin { job } = &p.workflow
            && let Some(ams) = job.bambu_ams()
            && ams.slots[0].filament_diameter_mm != r.filament_diameter_mm
        {
            return Err(invalid(
                "Bambu AMS slot 0 filament diameter must match recipe.filament_diameter_mm",
            ));
        }
        if let SupportPolicy::Breakaway { z_gap_mm, .. } = r.supports
            && z_gap_mm == 0.0
        {
            let has_dissimilar_ams = matches!(
                &p.workflow,
                JobWorkflow::CompleteMarlin { job }
                    if job.bambu_ams().is_some_and(BambuAms::has_dissimilar_support_interface)
            );
            if !has_dissimilar_ams {
                return Err(invalid(
                    "zero support contact Z gap requires a dissimilar AMS release support-interface material",
                ));
            }
        }
        if let Some(speeds) = &r.role_speeds {
            speeds.validate(p.max_print_feed_mm_s)?;
        }
        if let Some(accels) = &r.role_accelerations {
            let max_accel = match &p.workflow {
                JobWorkflow::CompleteMarlin { job } => job
                    .timing_model
                    .as_ref()
                    .map_or(500_000.0, |m| m.acceleration_mm_s2),
                _ => 500_000.0,
            };
            accels.validate(max_accel)?;
        }
        if let Some(first) = r.first_layer_height_mm
            && !self.admits_deposition(r.bead_width_mm, first)
        {
            return Err(invalid(
                "first layer height exceeds the printer/material deposition envelope",
            ));
        }
        if let Some(ironing) = &r.top_surface.ironing
            && ironing.speed_mm_s > p.max_print_feed_mm_s
        {
            return Err(invalid(
                "ironing speed must not exceed the printer maximum print feed",
            ));
        }
        let routed = matches!(p.workflow, JobWorkflow::FixedDualMarlin { .. });
        if !r.layer_pauses.is_empty()
            && (!matches!(p.workflow, JobWorkflow::CompleteMarlin { .. })
                || r.layer_pauses.iter().any(|lp| {
                    p.capabilities
                        .output_dialect
                        .layer_pause_gcode(lp.kind)
                        .is_none()
                }))
        {
            return Err(invalid(
                "layer pauses and manual filament changes require a single-extruder complete workflow dialect",
            ));
        }
        if routed
            && (r.role_speeds.is_some()
                || r.role_accelerations.is_some()
                || r.first_layer_height_mm.is_some()
                || r.process.minimum_layer_time_s > 0.0
                || r.skirt.is_some()
                || r.brim.is_some()
                || r.top_surface.one_wall_top
                || r.top_surface.ironing.is_some()
                || r.top_surface.uniform_outer_sheen
                || !matches!(r.scarf_seam, ScarfSeamPolicy::Disabled)
                || !r.compensation.is_identity())
        {
            return Err(invalid(
                "role speeds, role accelerations, first-layer height, cooling slowdown, skirt, brim, one-wall top, ironing, uniform outer sheen, scarf seams and dimensional compensation currently require a single-tool workflow",
            ));
        }
        if let JobWorkflow::FixedDualMarlin { job } = &p.workflow {
            if matches!(
                r.sparse_infill,
                SparseInfillPolicy::Grid
                    | SparseInfillPolicy::Gyroid
                    | SparseInfillPolicy::CrossHatch
                    | SparseInfillPolicy::Lightning
                    | SparseInfillPolicy::WebRoof { .. }
            ) {
                return Err(invalid(
                    "structured infill currently requires a single-tool workflow",
                ));
            }
            for tool in &job.tools {
                if tool.process(r).minimum_layer_time_s > 0.0 {
                    return Err(invalid(
                        "cooling slowdown currently requires a single-tool workflow",
                    ));
                }
                if tool.process(r).max_bridge_span_mm != r.process.max_bridge_span_mm {
                    return Err(invalid(
                        "tool-specific bridge span requires a qualified regional anchor consumer",
                    ));
                }
            }
        }
        let selected_height = self.select_layer_height()?.height_mm;
        if !self.admits_deposition(r.bead_width_mm, selected_height) {
            return Err(invalid(
                "nominal recipe deposition exceeds printer envelope",
            ));
        }
        if let JobWorkflow::FixedDualMarlin { job } = &p.workflow {
            for assignment in &job.assignments {
                if let Some(interior) = &assignment.interior {
                    let OccurrenceMaterial::Uniform { material_id } = &assignment.material else {
                        unreachable!("validated uniform binding")
                    };
                    let tool = &job.tools
                        [usize::from(job.resolve_tool(material_id, Some(&interior.tool_id))?)];
                    if interior.bead_width_mm <= r.bead_width_mm
                        || !tool.admits_deposition(interior.bead_width_mm, selected_height)
                        || !self.admits_deposition(interior.bead_width_mm, selected_height)
                    {
                        return Err(invalid(
                            "mixed interior width exceeds the captured common-height planning/tool envelope",
                        ));
                    }
                }
            }
            for (index, tool) in job.tools.iter().enumerate() {
                let process = self.process_for_tool(Some(index as u8))?;
                process.policy.validate_printer(p)?;
                if !tool.admits_deposition(tool.waste_bead_width_mm, selected_height) {
                    return Err(invalid(
                        "nominal routed waste bead exceeds captured tool/profile envelope",
                    ));
                }
                let area = ((tool.waste_bead_width_mm - selected_height) * selected_height
                    + std::f64::consts::PI * (selected_height * 0.5).powi(2))
                    * process.flow_multiplier;
                for (speed_factor, flow_factor) in [
                    (1.0, 1.0),
                    (
                        process.policy.first_layer_speed_factor,
                        process.policy.first_layer_flow_factor,
                    ),
                    (
                        process.policy.bridge_speed_factor,
                        process.policy.bridge_flow_factor,
                    ),
                    (
                        process.policy.first_layer_speed_factor
                            * process.policy.bridge_speed_factor,
                        process.policy.first_layer_flow_factor * process.policy.bridge_flow_factor,
                    ),
                ] {
                    let feed = (process.speed_mm_s
                        * speed_factor
                        * 60.0
                        * program_coordinates::PROGRAM_F_SCALE)
                        .round()
                        / program_coordinates::PROGRAM_F_SCALE;
                    let flow = area * flow_factor * feed / 60.0;
                    if !feed.is_finite()
                        || feed < 0.000001
                        || feed / 60.0 > tool.max_feed_mm_s.min(p.max_print_feed_mm_s)
                        || !flow.is_finite()
                        || flow <= 0.0
                        || flow > process.max_volumetric_flow_mm3_s
                    {
                        return Err(invalid("tool process exceeds captured feed/flow limits"));
                    }
                }
            }
        }
        if !matches!(r.supports, SupportPolicy::Disabled) && !p.capabilities.generated_supports {
            return Err(invalid(
                "breakaway supports require declared generated_supports capability",
            ));
        }
        let area = ((r.bead_width_mm - selected_height) * selected_height
            + std::f64::consts::PI * (selected_height / 2.0).powi(2))
            * r.flow_multiplier;
        let filament_area = std::f64::consts::PI * (r.filament_diameter_mm / 2.0).powi(2);
        let flow = r.print_speed_mm_s * area;
        let extrusion_per_mm = area / filament_area;
        if !area.is_finite()
            || area <= 0.0
            || !filament_area.is_finite()
            || filament_area <= 0.0
            || !flow.is_finite()
            || flow <= 0.0
            // A single-tool deposition slows to the flow ceiling instead.
            || (routed && flow > self.effective_max_volumetric_flow_mm3_s())
            || !extrusion_per_mm.is_finite()
            || extrusion_per_mm <= 0.0
            || r.print_speed_mm_s > p.max_print_feed_mm_s
            || r.travel_speed_mm_s > p.max_travel_feed_mm_s
            || !(r.travel_speed_mm_s * 60.0).is_finite()
            || r.travel_speed_mm_s * 60.0 < 0.000001
            || (r.travel_speed_mm_s * 60.0 * program_coordinates::PROGRAM_F_SCALE).round()
                / program_coordinates::PROGRAM_F_SCALE
                / 60.0
                > p.max_travel_feed_mm_s
        {
            return Err(invalid(
                "recipe exceeds printer feed/rounded-bead flow limits or numeric range",
            ));
        }
        for (speed_factor, flow_factor) in [
            (1.0, 1.0),
            (
                r.process.first_layer_speed_factor,
                r.process.first_layer_flow_factor,
            ),
            (r.process.bridge_speed_factor, r.process.bridge_flow_factor),
            (
                r.process.first_layer_speed_factor * r.process.bridge_speed_factor,
                r.process.first_layer_flow_factor * r.process.bridge_flow_factor,
            ),
        ] {
            let process_flow = flow * speed_factor * flow_factor;
            let feed = r.print_speed_mm_s * speed_factor * 60.0;
            let process_extrusion = extrusion_per_mm * flow_factor;
            if !feed.is_finite()
                || feed < 0.000001
                || (feed * 1_000_000.0).round() / 1_000_000.0 / 60.0 > p.max_print_feed_mm_s
                || !process_extrusion.is_finite()
                || process_extrusion <= 0.0
                || !process_flow.is_finite()
                || process_flow <= 0.0
                || (routed && process_flow > self.effective_max_volumetric_flow_mm3_s())
            {
                return Err(invalid(
                    "process override exceeds printer feed/flow or serialized precision",
                ));
            }
        }
        if let JobWorkflow::CompleteMarlin { job } = &p.workflow {
            let length = (job.prime_end_mm[0] - job.prime_start_mm[0])
                .hypot(job.prime_end_mm[1] - job.prime_start_mm[1])
                .hypot(job.prime_end_mm[2] - job.prime_start_mm[2]);
            let prime_flow =
                job.prime_filament_length_mm * filament_area * job.prime_speed_mm_s / length;
            let prime_feed = (job.prime_speed_mm_s * 60_000_000.0).round() / 1_000_000.0;
            if !prime_feed.is_finite()
                || prime_feed <= 0.0
                || prime_feed / 60.0 > p.max_print_feed_mm_s
            {
                return Err(invalid(
                    "priming feed exceeds printer limit at serialized precision",
                ));
            }
            if !prime_flow.is_finite() || prime_flow > self.effective_max_volumetric_flow_mm3_s() {
                return Err(invalid("priming exceeds declared volumetric flow limit"));
            }
        }
        if let JobWorkflow::FixedDualMarlin { job } = &p.workflow {
            if !matches!(r.supports, SupportPolicy::Disabled)
                || (!matches!(r.sparse_infill, SparseInfillPolicy::Fine)
                    && !job.has_bound_interior())
                || !matches!(r.process.retraction, RetractionPolicy::Disabled)
            {
                return Err(invalid(
                    "fixed-dual combined deposition requires an explicit interior tool, without supports or body retraction",
                ));
            }
            for (index, tool) in job.tools.iter().enumerate() {
                let tool_filament_area =
                    std::f64::consts::PI * (tool.filament_diameter_mm * 0.5).powi(2);
                let waste_length = (tool.waste_line_xy_mm[1][0] - tool.waste_line_xy_mm[0][0])
                    .hypot(tool.waste_line_xy_mm[1][1] - tool.waste_line_xy_mm[0][1]);
                let process = self.process_for_tool(Some(index as u8))?;
                let height = selected_height;
                let waste_area = ((tool.waste_bead_width_mm - height) * height
                    + std::f64::consts::PI * (height * 0.5).powi(2))
                    * process.flow_multiplier
                    * process.policy.first_layer_flow_factor.min(1.0);
                if !tool_filament_area.is_finite()
                    || tool_filament_area <= 0.0
                    || !waste_length.is_finite()
                    || waste_length <= 0.0
                    || !tool.admits_deposition(tool.waste_bead_width_mm, selected_height)
                    || waste_area * waste_length < tool.minimum_reprime_volume_mm3
                {
                    return Err(invalid(
                        "fixed-dual waste or loaded-tool recipe envelope is invalid",
                    ));
                }
            }
        }
        json_bytes(self, MAX_INTENT_JSON_BYTES as usize)?;
        Ok(())
    }
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DepositionKind {
    Perimeter,
    SolidFill,
    BottomSkin,
    TopSkin,
    SparseFill,
    Bridge,
    Support,
    SupportInterface,
    SeparatorWall,
    /// Closed first-layer loops around the whole footprint at a distance:
    /// intentional non-model deposition that primes the nozzle.
    Skirt,
    /// Closed first-layer loops attached to the part's outline, widening its
    /// bed contact: intentional non-model deposition removed after printing.
    Brim,
    /// Micro-extrusion 45° nozzle-ironing pass over exposed top surfaces:
    /// intentional non-model surface smoothing.
    Ironing,
}
impl DepositionKind {
    /// Skirt and brim: intentional first-layer non-model deposition.
    pub fn is_adhesion(self) -> bool {
        matches!(self, Self::Skirt | Self::Brim)
    }
    /// Generated support construction.
    pub fn is_support(self) -> bool {
        matches!(self, Self::Support | Self::SupportInterface)
    }
    /// Top-surface nozzle ironing pass.
    pub fn is_ironing(self) -> bool {
        matches!(self, Self::Ironing)
    }
    /// Deposition of the part itself: neither support, adhesion nor ironing.
    pub fn is_model(self) -> bool {
        !self.is_support() && !self.is_adhesion() && !self.is_ironing()
    }
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum DepositionOwner {
    MandatorySkin {
        skin: ProcessSkinKind,
    },
    Regional {
        region_index: u16,
    },
    /// Immutable original construction wall. Actual multi-boundary/site/depth
    /// correspondence remains internal to WallPlan, not persisted here.
    Wall,
    /// One straight continuous Bridge. Its middle path point is the sole
    /// Regional/MandatorySkin transition; no other ownership crossing is admitted.
    RegionalSkinBridge {
        region_index: u16,
        skin: ProcessSkinKind,
        skin_first: bool,
    },
}
impl DepositionOwner {
    pub const fn skin_kind(self) -> Option<ProcessSkinKind> {
        match self {
            Self::MandatorySkin { skin } => Some(skin),
            Self::Regional { .. } | Self::Wall | Self::RegionalSkinBridge { .. } => None,
        }
    }
}

/// Conservative central-rectangle width of the nominal stadium bead. This
/// full-height inner core is a software model, not measured adhesion strength.
pub fn nominal_stadium_core_width_mm(width: f64, height: f64) -> Option<f64> {
    if !width.is_finite() || !height.is_finite() || height <= 0.0 || width <= height {
        return None;
    }
    let core = (width - height).next_down();
    (core.is_finite() && core > 0.0).then_some(core)
}
/// Nominal bead width for every actual edge of a path. Per-edge values are
/// ordered with the path's actual edges, including the explicit closing edge.
#[derive(Debug, Clone, Serialize, TS, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WidthProfile {
    Constant { width_mm: f64 },
    PerEdge { widths_mm: Vec<f64> },
}
impl<'de> Deserialize<'de> for WidthProfile {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::DeserializeSeed;
        WidthProfileSeed(&mut SegmentBudget::new()).deserialize(d)
    }
}
impl WidthProfile {
    /// Uniform nominal width only; a varying profile has no single width and
    /// never reports its first varying edge.
    pub fn constant_width_mm(&self) -> Option<f64> {
        match self {
            Self::Constant { width_mm } => Some(*width_mm),
            Self::PerEdge { .. } => None,
        }
    }
    fn validate_values(&self) -> Result<(), ManufacturingError> {
        match self {
            Self::Constant { width_mm } => positive(std::slice::from_ref(width_mm)),
            Self::PerEdge { widths_mm } => {
                if widths_mm.len() > MAX_PLAN_COUNT {
                    return Err(resource("deposition width allocation limit exceeded"));
                }
                if widths_mm
                    .iter()
                    .any(|width| !width.is_finite() || *width <= 0.0)
                {
                    return Err(invalid("deposition widths must be finite and positive"));
                }
                Ok(())
            }
        }
    }
    fn validate_for(&self, points_len: usize, height_mm: f64) -> Result<(), ManufacturingError> {
        positive(&[height_mm])?;
        if points_len < 2 {
            return Err(invalid("deposition path requires at least two points"));
        }
        match self {
            Self::Constant { width_mm } => {
                if !width_mm.is_finite() || *width_mm <= 0.0 || height_mm > *width_mm {
                    return Err(invalid("path requires finite positive bead dimensions"));
                }
            }
            Self::PerEdge { widths_mm } => {
                if widths_mm.len() > MAX_PLAN_COUNT {
                    return Err(resource("deposition width allocation limit exceeded"));
                }
                if widths_mm.len() != points_len - 1 {
                    return Err(invalid("path requires exactly one width per actual edge"));
                }
                if widths_mm
                    .iter()
                    .any(|width| !width.is_finite() || *width <= 0.0 || height_mm > *width)
                {
                    return Err(invalid("path requires finite positive bead dimensions"));
                }
            }
        }
        Ok(())
    }
}
/// One actual path edge. `points_mm` always contains exactly its two endpoints.
#[derive(Debug, Clone, Copy)]
pub struct DepositionEdge<'a> {
    pub points_mm: &'a [[f64; 3]],
    pub width_mm: f64,
}
#[derive(Debug, Clone, Copy)]
enum EdgeWidths<'a> {
    Constant(f64),
    PerEdge(&'a [f64]),
}
/// Validated, allocation-free view over a path's actual edges. Mutation of the
/// source path invalidates this view.
#[derive(Debug, Clone, Copy)]
pub struct DepositionEdges<'a> {
    points_mm: &'a [[f64; 3]],
    widths: EdgeWidths<'a>,
    front: usize,
    back: usize,
    len: usize,
}
impl<'a> DepositionEdges<'a> {
    /// Access an edge by its absolute index in the original path, regardless
    /// of the current iterator cursor. Returns `None` past the actual edges.
    pub fn edge(&self, index: usize) -> Option<DepositionEdge<'a>> {
        if index >= self.len {
            return None;
        }
        let width_mm = match self.widths {
            EdgeWidths::Constant(width_mm) => width_mm,
            EdgeWidths::PerEdge(widths_mm) => *widths_mm.get(index)?,
        };
        Some(DepositionEdge {
            points_mm: self.points_mm.get(index..index + 2)?,
            width_mm,
        })
    }
}
impl<'a> Iterator for DepositionEdges<'a> {
    type Item = DepositionEdge<'a>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.front >= self.back {
            return None;
        }
        let index = self.front;
        self.front += 1;
        self.edge(index)
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.back - self.front;
        (remaining, Some(remaining))
    }
    fn nth(&mut self, n: usize) -> Option<Self::Item> {
        let Some(index) = self.front.checked_add(n) else {
            self.front = self.back;
            return None;
        };
        if index >= self.back {
            self.front = self.back;
            return None;
        }
        self.front = index + 1;
        self.edge(index)
    }
}
impl<'a> DoubleEndedIterator for DepositionEdges<'a> {
    fn next_back(&mut self) -> Option<Self::Item> {
        if self.front >= self.back {
            return None;
        }
        self.back -= 1;
        self.edge(self.back)
    }
    fn nth_back(&mut self, n: usize) -> Option<Self::Item> {
        let Some(offset) = n.checked_add(1) else {
            self.back = self.front;
            return None;
        };
        let Some(index) = self.back.checked_sub(offset) else {
            self.back = self.front;
            return None;
        };
        if index < self.front {
            self.back = self.front;
            return None;
        }
        self.back = index;
        self.edge(index)
    }
}
impl ExactSizeIterator for DepositionEdges<'_> {}
#[derive(Debug, Clone, Serialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct DepositionPath {
    pub material_domain: Option<MaterialDomainRef>,
    pub kind: DepositionKind,
    /// Immutable original construction purpose, never inferred from Bridge shape.
    pub owner: Option<DepositionOwner>,
    pub width: WidthProfile,
    /// Explicit occupied interval; upper endpoint belongs to the owning layer.
    pub physical_z_mm: [f64; 2],
    pub points_mm: Vec<[f64; 3]>,
    /// Runs of points that lie on one circle, in point order. The points stay
    /// the path's geometry for every planar check; an arc-capable printer
    /// receives each run as one circular move.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(as = "Option<Vec<ArcRun>>", optional)]
    pub arcs: Vec<ArcRun>,
    /// The bead lies on the part's exposed surface: a wall's outermost lane
    /// against the part boundary, or top skin with no material deposited
    /// directly above it. Exposed walls take the outer-wall speed and exposed
    /// top skin the top-skin speed; covered top skin is internal solid and
    /// takes the solid-infill speed. Only Wall-owned paths (a wall lowered to
    /// Bridge keeps it) and mandatory TopSkin paths may set it; serialized
    /// only when true.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[ts(as = "Option<bool>", optional)]
    pub exposed: bool,
    /// Runs of edges that join two roads of this continuous path along the
    /// inside of a wall, in point order. Every other edge belongs to a road
    /// and keeps its role's geometry rules; a connector keeps only the
    /// generic ones and its own (see [`DepositionPath::validate_connectors`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(as = "Option<Vec<ConnectorRun>>", optional)]
    pub connectors: Vec<ConnectorRun>,
    /// Runs of edges (`first..last`) on a Wall-owned path whose bead cross-section
    /// overhangs the previous layer's material, driving graduated overhang speed
    /// slowdown, overhang cooling fan boost, and inner-first wall precedence.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(as = "Option<Vec<OverhangRun>>", optional)]
    pub overhangs: Vec<OverhangRun>,
    /// Optional AMS filament slot override (`0..=15`) for multi-color per-occurrence
    /// model paths. Omitted when primary slot 0 or non-AMS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub ams_slot: Option<u8>,
}

/// Consecutive edges `first..last` (points `first..=last`) of a wall path that
/// overhang the lower layer's material in severity band `1..=4`
/// (1: 10–25%, 2: 25–50%, 3: 50–75%, 4: 75–100% unsupported width).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct OverhangRun {
    pub first: u32,
    pub last: u32,
    pub band: u8,
}

/// Longest connector joining two roads of one continuous path. PrusaSlicer's
/// infill anchors default to 12 mm; a connector also never leaves the bead
/// band inside a wall, so its length only bounds how far one runs.
pub const MAX_CONNECTOR_LENGTH_MM: f64 = 10.0;

/// Edges `first..last` (points `first..=last`) of a path that connect two of
/// its roads along the inside of a wall.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ConnectorRun {
    pub first: u32,
    pub last: u32,
}

/// Largest distance of a run's points from its circle. The commanded arc and
/// the planned points agree within this, the same as the lateral command
/// allowance for a straight bead.
pub const MAX_ARC_POINT_DEVIATION_MM: f64 = 0.001;
/// Largest distance between a run's arc and the chord between two of its
/// consecutive points: half the default profile tolerance. The points stay a
/// faithful polyline of the arc for every planar check.
pub const MAX_ARC_SAGITTA_MM: f64 = 0.005;
/// Smallest arc radius planned; tighter curves stay chords.
pub const MIN_ARC_RADIUS_MM: f64 = 0.5;
/// Largest arc radius planned; flatter curves stay chords.
pub const MAX_ARC_RADIUS_MM: f64 = 1000.0;
/// Largest sweep of one run, so a run's direction and extent are never
/// ambiguous; a full circle is two runs.
pub const MAX_ARC_SWEEP_RADIANS: f64 = 1.5 * std::f64::consts::PI;

/// Largest distance a firmware's own segmentation of an emitted arc may
/// leave from the true circle. The run's points already sit within
/// [`MAX_ARC_POINT_DEVIATION_MM`] of it, so together they stay within the
/// recorded profile tolerance. A run the firmware would render worse stays
/// chords.
pub const MAX_FIRMWARE_ARC_DEVIATION_MM: f64 = PROFILE_TOLERANCE_MM - MAX_ARC_POINT_DEVIATION_MM;
/// Shortest straight distance between an emitted arc's ends. Firmware derives
/// the sweep from atan2 of the rounded ends and center; well above output
/// rounding, its sign and so its direction cannot flip.
pub const MIN_ARC_CHORD_MM: f64 = 0.05;

/// How a firmware lowers one G2/G3 into straight segments, as its source
/// does it with stock configuration. A declaration, not a measurement.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ArcFirmware {
    /// Klipper `gcode_arcs`: `max(1, floor(length / resolution))` segments.
    Klipper { resolution_mm: f64 },
    /// Marlin 2 `G2_G3.cpp`: at least `ceil(min_circle_segments * sweep / 2pi)`
    /// segments of nominal `max_segment_mm`, kept between both segment limits.
    Marlin {
        min_segment_mm: f64,
        max_segment_mm: f64,
        min_circle_segments: f64,
    },
    /// Prusa Buddy `G2_G3.cpp`: segment length from a chord deviation, kept
    /// between both limits; `max(1, floor(length / segment + 0.8))` segments.
    /// Its feedrate term only shortens segments, so leaving it out is safe.
    Deviation {
        max_deviation_mm: f64,
        min_segment_mm: f64,
        max_segment_mm: f64,
    },
}
impl ArcFirmware {
    /// Stock behaviour of each single-tool dialect's firmware. The generic
    /// Cartesian dialect writes Marlin-flavoured moves and takes stock Marlin;
    /// firmware this project cannot read (Bambu Lab) takes the most
    /// conservative model. The fixed-dual dialect has no arcs.
    pub fn for_dialect(dialect: OutputDialect) -> Option<Self> {
        const CONSERVATIVE: ArcFirmware = ArcFirmware::Deviation {
            max_deviation_mm: 0.02,
            min_segment_mm: 0.1,
            max_segment_mm: 2.0,
        };
        match dialect {
            OutputDialect::Marlin2FixedDualGcodeV1 => None,
            OutputDialect::Marlin2SingleExtruderGcodeV1
            | OutputDialect::CartesianAbsoluteGcodeV1 => Some(Self::Marlin {
                min_segment_mm: 0.1,
                max_segment_mm: 1.0,
                min_circle_segments: 72.0,
            }),
            OutputDialect::KlipperSingleExtruderGcodeV1 => {
                Some(Self::Klipper { resolution_mm: 1.0 })
            }
            OutputDialect::PrusaMarlinSingleExtruderGcodeV1 | OutputDialect::BambuLabGcode3mfV1 => {
                Some(CONSERVATIVE)
            }
        }
    }
    /// Straight segments the firmware cuts an arc of this radius and sweep into.
    pub fn segments(&self, radius_mm: f64, sweep_radians: f64) -> f64 {
        let length = radius_mm * sweep_radians;
        match *self {
            Self::Klipper { resolution_mm } => (length / resolution_mm).floor().max(1.0),
            Self::Marlin {
                min_segment_mm,
                max_segment_mm,
                min_circle_segments,
            } => {
                let minimum = (min_circle_segments * sweep_radians / std::f64::consts::TAU)
                    .ceil()
                    .max(1.0);
                let nominal = (length / max_segment_mm).floor().max(minimum);
                let nominal_mm = length / nominal;
                if nominal_mm > max_segment_mm {
                    (length / max_segment_mm).ceil()
                } else if nominal_mm < min_segment_mm {
                    (length / min_segment_mm).floor().max(1.0)
                } else {
                    nominal
                }
            }
            Self::Deviation {
                max_deviation_mm,
                min_segment_mm,
                max_segment_mm,
            } => {
                let segment = (8.0 * radius_mm * max_deviation_mm)
                    .sqrt()
                    .clamp(min_segment_mm, max_segment_mm);
                (length / segment + 0.8).floor().max(1.0)
            }
        }
    }
    /// Largest distance between the true circle and the firmware's segments.
    pub fn deviation_mm(&self, radius_mm: f64, sweep_radians: f64) -> f64 {
        let half = sweep_radians / (2.0 * self.segments(radius_mm, sweep_radians));
        radius_mm * (1.0 - half.cos())
    }
}

/// Consecutive points `first..=last` of a path on one horizontal circle.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ArcRun {
    pub first: u32,
    pub last: u32,
    pub center_mm: [f64; 2],
    /// Clockwise seen from +Z (G2); otherwise counter-clockwise (G3).
    pub clockwise: bool,
}
impl ArcRun {
    /// The run's radius: the distance of its first point from the center.
    pub fn radius_mm(&self, points: &[[f64; 3]]) -> f64 {
        let p = points[self.first as usize];
        (p[0] - self.center_mm[0]).hypot(p[1] - self.center_mm[1])
    }
    /// Signed angle swept from `a` to `b` about the center, in the run's
    /// direction; positive for a valid step.
    pub fn step_radians(&self, a: [f64; 3], b: [f64; 3]) -> f64 {
        let (ax, ay) = (a[0] - self.center_mm[0], a[1] - self.center_mm[1]);
        let (bx, by) = (b[0] - self.center_mm[0], b[1] - self.center_mm[1]);
        let angle = (ax * by - ay * bx).atan2(ax * bx + ay * by);
        if self.clockwise { -angle } else { angle }
    }
}
impl<'de> Deserialize<'de> for DepositionPath {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::DeserializeSeed;
        PathSeed(&mut SegmentBudget::new()).deserialize(d)
    }
}
impl DepositionPath {
    pub fn height_mm(&self) -> f64 {
        self.physical_z_mm[1] - self.physical_z_mm[0]
    }
    /// Validate cardinality and dimensions once, then borrow the actual edges.
    /// Constant-width paths iterate without cloning or allocating.
    pub fn checked_edges(&self) -> Result<DepositionEdges<'_>, ManufacturingError> {
        if !self.physical_z_mm.iter().all(|z| z.is_finite()) {
            return Err(invalid("path requires finite positive bead dimensions"));
        }
        self.width
            .validate_for(self.points_mm.len(), self.height_mm())?;
        let widths = match &self.width {
            WidthProfile::Constant { width_mm } => EdgeWidths::Constant(*width_mm),
            WidthProfile::PerEdge { widths_mm } => EdgeWidths::PerEdge(widths_mm),
        };
        let len = self.points_mm.len() - 1;
        Ok(DepositionEdges {
            points_mm: &self.points_mm,
            widths,
            front: 0,
            back: len,
            len,
        })
    }
    /// Reverse point order and the per-edge widths that follow those points.
    /// A mixed Regional/Mandatory skin bridge toggles its actual first portion.
    pub fn reverse(&mut self) {
        let last = (self.points_mm.len() - 1) as u32;
        for arc in &mut self.arcs {
            (arc.first, arc.last) = (last - arc.last, last - arc.first);
            arc.clockwise = !arc.clockwise;
        }
        self.arcs.reverse();
        for run in &mut self.connectors {
            (run.first, run.last) = (last - run.last, last - run.first);
        }
        self.connectors.reverse();
        for run in &mut self.overhangs {
            (run.first, run.last) = (last - run.last, last - run.first);
        }
        self.overhangs.reverse();
        self.points_mm.reverse();
        if let WidthProfile::PerEdge { widths_mm } = &mut self.width {
            widths_mm.reverse();
        }
        if let Some(DepositionOwner::RegionalSkinBridge { skin_first, .. }) = &mut self.owner {
            *skin_first = !*skin_first;
        }
    }
    /// Rotate a closed path so `seam_index` names its first actual edge. The
    /// explicit closing duplicate and each edge's width follow the rotation.
    pub fn rotate_closed(&mut self, seam_index: usize) -> Result<(), ManufacturingError> {
        let vertices = self.points_mm.len().saturating_sub(1);
        if vertices < 2 || self.points_mm.first() != self.points_mm.last() {
            return Err(invalid(
                "closed rotation requires an explicit closing duplicate",
            ));
        }
        if seam_index >= vertices {
            return Err(invalid("closed rotation seam is outside its actual edges"));
        }
        self.checked_edges()?;
        if seam_index == 0 {
            return Ok(());
        }
        // A run the seam falls inside is split there; the rest move with it.
        let seam = seam_index as u32;
        let count = vertices as u32;
        let mut arcs = Vec::with_capacity(self.arcs.len() + 1);
        for arc in &self.arcs {
            let pieces = if arc.first < seam && seam < arc.last {
                [Some((arc.first, seam)), Some((seam, arc.last))]
            } else {
                [Some((arc.first, arc.last)), None]
            };
            for (first, last) in pieces.into_iter().flatten() {
                if last - first < 2 {
                    continue;
                }
                let shift = |i: u32| (i + count - seam) % count;
                let (first, last) = (shift(first), shift(last));
                // A run ending on the old closing duplicate ends on the new one.
                let last = if last == 0 { count } else { last };
                arcs.push(ArcRun {
                    first,
                    last,
                    ..*arc
                });
            }
        }
        arcs.sort_by_key(|arc| arc.first);
        self.arcs = arcs;
        if !self.overhangs.is_empty() {
            let mut overhangs = Vec::with_capacity(self.overhangs.len() + 1);
            for run in &self.overhangs {
                let pieces = if run.first < seam && seam < run.last {
                    [Some((run.first, seam)), Some((seam, run.last))]
                } else {
                    [Some((run.first, run.last)), None]
                };
                for (first, last) in pieces.into_iter().flatten() {
                    if last <= first {
                        continue;
                    }
                    let shift = |i: u32| (i + count - seam) % count;
                    let (first, last) = (shift(first), shift(last));
                    let last = if last == 0 { count } else { last };
                    overhangs.push(OverhangRun {
                        first,
                        last,
                        band: run.band,
                    });
                }
            }
            overhangs.sort_by_key(|r| r.first);
            let mut merged: Vec<OverhangRun> = Vec::with_capacity(overhangs.len());
            for run in overhangs {
                if let Some(prev) = merged.last_mut()
                    && prev.last == run.first
                    && prev.band == run.band
                {
                    prev.last = run.last;
                } else {
                    merged.push(run);
                }
            }
            self.overhangs = merged;
        }
        self.points_mm[..vertices].rotate_left(seam_index);
        let closing = self.points_mm[0];
        self.points_mm[vertices] = closing;
        if let WidthProfile::PerEdge { widths_mm } = &mut self.width {
            widths_mm.rotate_left(seam_index);
        }
        Ok(())
    }
    /// Every run is ordered, disjoint, horizontal, of constant width, within
    /// its radius limits, turning one way by less than half a turn per edge
    /// and [`MAX_ARC_SWEEP_RADIANS`] in all, with every point within
    /// [`MAX_ARC_POINT_DEVIATION_MM`] of the circle through its first point
    /// and every chord within [`MAX_ARC_SAGITTA_MM`] of the arc.
    /// Whether edge `index` lies in a connector run.
    pub fn is_connector_edge(&self, index: usize) -> bool {
        self.connectors
            .iter()
            .any(|run| (run.first as usize) <= index && index < run.last as usize)
    }
    /// Overhang severity band (`0` supported, `1..=4` overhanging) of edge `index`.
    pub fn overhang_band(&self, index: usize) -> u8 {
        if self.overhangs.is_empty() {
            return 0;
        }
        let target = index as u32;
        match self.overhangs.binary_search_by(|run| {
            if run.last <= target {
                std::cmp::Ordering::Less
            } else if run.first > target {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        }) {
            Ok(pos) => self.overhangs[pos].band,
            Err(_) => 0,
        }
    }
    /// Whether this path has any overhanging edge run.
    pub fn has_overhang(&self) -> bool {
        !self.overhangs.is_empty()
    }
    /// Maximum overhang severity band (`0..=4`) across this path.
    pub fn max_overhang_band(&self) -> u8 {
        self.overhangs.iter().map(|r| r.band).max().unwrap_or(0)
    }
    /// Overhang runs are ordered, disjoint, non-empty, within `0..edges`, band in `1..=4`,
    /// and allowed only on Wall-owned Perimeter paths.
    pub fn validate_overhangs(&self) -> Result<(), ManufacturingError> {
        if self.overhangs.is_empty() {
            return Ok(());
        }
        if self.owner != Some(DepositionOwner::Wall) || self.kind != DepositionKind::Perimeter {
            return Err(invalid(
                "overhang runs are allowed only on Wall-owned Perimeter paths",
            ));
        }
        let edges = self.points_mm.len().saturating_sub(1);
        let mut previous_last = 0usize;
        for (i, run) in self.overhangs.iter().enumerate() {
            let (first, last) = (run.first as usize, run.last as usize);
            if !(1..=4).contains(&run.band)
                || last <= first
                || last > edges
                || (i > 0 && first < previous_last)
            {
                return Err(invalid(
                    "overhang runs must be ordered, disjoint, non-empty and use band 1..=4",
                ));
            }
            previous_last = last;
        }
        Ok(())
    }
    /// Point ranges `first..=last` of the roads between connectors.
    pub fn road_ranges(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        let last = self.points_mm.len().saturating_sub(1);
        let mut start = 0usize;
        let mut runs = self.connectors.iter();
        std::iter::from_fn(move || {
            if start > last {
                return None;
            }
            match runs.next() {
                Some(run) => {
                    let road = (start, run.first as usize);
                    start = run.last as usize;
                    Some(road)
                }
                None => {
                    let road = (start, last);
                    start = last + 1;
                    Some(road)
                }
            }
        })
    }
    /// Connector runs are ordered, disjoint, interior (a road on each side),
    /// open-path only, of one width and at most [`MAX_CONNECTOR_LENGTH_MM`].
    /// Where they lie is replay's to check against actual walls.
    pub fn validate_connectors(&self) -> Result<(), ManufacturingError> {
        if self.connectors.is_empty() {
            return Ok(());
        }
        let n = self.points_mm.len();
        if self.points_mm.first() == self.points_mm.last() || !self.arcs.is_empty() {
            return Err(invalid("connected roads form one open path without arcs"));
        }
        let mut previous_last = 0usize;
        for run in &self.connectors {
            let (first, last) = (run.first as usize, run.last as usize);
            if first <= previous_last || last <= first || last + 1 >= n {
                return Err(invalid(
                    "connector runs must be ordered, disjoint and between two roads",
                ));
            }
            previous_last = last;
            let length: f64 = self.points_mm[first..=last]
                .windows(2)
                .map(|e| (e[1][0] - e[0][0]).hypot(e[1][1] - e[0][1]))
                .sum();
            if !length.is_finite() || length > MAX_CONNECTOR_LENGTH_MM {
                return Err(invalid("connector exceeds its recorded length limit"));
            }
            if let WidthProfile::PerEdge { widths_mm } = &self.width
                && widths_mm[first..last]
                    .iter()
                    .any(|w| *w != widths_mm[first - 1])
            {
                return Err(invalid("a connector keeps its roads' bead width"));
            }
        }
        Ok(())
    }
    pub fn validate_arcs(&self) -> Result<(), ManufacturingError> {
        let mut previous_last = 0u32;
        for (k, arc) in self.arcs.iter().enumerate() {
            let (first, last) = (arc.first as usize, arc.last as usize);
            if last >= self.points_mm.len()
                || arc.last < arc.first + 2
                || (k > 0 && arc.first < previous_last)
                || !arc.center_mm.iter().all(|v| v.is_finite())
            {
                return Err(invalid(
                    "arc runs must be ordered, disjoint and span two edges",
                ));
            }
            previous_last = arc.last;
            let radius = arc.radius_mm(&self.points_mm);
            if !(MIN_ARC_RADIUS_MM..=MAX_ARC_RADIUS_MM).contains(&radius) {
                return Err(invalid("arc radius is outside the planned arc limits"));
            }
            let z = self.points_mm[first][2];
            let mut sweep = 0.0;
            for i in first..last {
                let (a, b) = (self.points_mm[i], self.points_mm[i + 1]);
                let step = arc.step_radians(a, b);
                sweep += step;
                let deviation =
                    ((b[0] - arc.center_mm[0]).hypot(b[1] - arc.center_mm[1]) - radius).abs();
                let half = (b[0] - a[0]).hypot(b[1] - a[1]) * 0.5;
                let sagitta = radius - (radius * radius - half * half).max(0.0).sqrt();
                if b[2] != z
                    || !(step > 0.0 && step < std::f64::consts::PI)
                    || deviation > MAX_ARC_POINT_DEVIATION_MM
                    || sagitta > MAX_ARC_SAGITTA_MM
                {
                    return Err(invalid(&format!(
                        "arc run points must stay on one horizontal circle, turning one way: run {first}..{last} of {} points, edge {i}, step {step}, deviation {deviation}, sagitta {sagitta}, z {} vs {z}",
                        self.points_mm.len(),
                        b[2]
                    )));
                }
                if let WidthProfile::PerEdge { widths_mm } = &self.width
                    && widths_mm[i] != widths_mm[first]
                {
                    return Err(invalid("an arc run has one bead width"));
                }
            }
            if sweep > MAX_ARC_SWEEP_RADIANS {
                return Err(invalid("arc run sweeps more than its planned limit"));
            }
        }
        Ok(())
    }
    fn validate_owner(&self) -> Result<(), ManufacturingError> {
        if !self.physical_z_mm.iter().all(|z| z.is_finite()) {
            return Err(invalid("path requires finite positive bead dimensions"));
        }
        self.width
            .validate_for(self.points_mm.len(), self.height_mm())?;
        self.validate_arcs()?;
        self.validate_connectors()?;
        self.validate_overhangs()?;
        if self.kind == DepositionKind::Bridge
            && !matches!(self.owner, Some(DepositionOwner::RegionalSkinBridge { .. }))
            && self.owner != Some(DepositionOwner::Wall)
            && self.points_mm.first() != self.points_mm.last()
            && self.road_ranges().any(|(first, last)| last != first + 1)
        {
            return Err(invalid(
                "ordinary open Bridge rows require two points per road; a transition requires explicit mixed ownership",
            ));
        }
        let valid = match self.kind {
            DepositionKind::BottomSkin => {
                self.owner
                    == Some(DepositionOwner::MandatorySkin {
                        skin: ProcessSkinKind::BottomSkin,
                    })
            }
            DepositionKind::TopSkin => {
                self.owner
                    == Some(DepositionOwner::MandatorySkin {
                        skin: ProcessSkinKind::TopSkin,
                    })
            }
            // Every Perimeter is a construction wall. A wall may be relabelled
            // to Bridge during construction while its immutable ownership stays.
            DepositionKind::Bridge => true,
            DepositionKind::Perimeter => self.owner == Some(DepositionOwner::Wall),
            DepositionKind::SolidFill | DepositionKind::SparseFill => {
                self.owner.is_none() || matches!(self.owner, Some(DepositionOwner::Regional { .. }))
            }
            _ => self.owner.is_none(),
        };
        let exposable = self.owner == Some(DepositionOwner::Wall)
            || (self.kind == DepositionKind::TopSkin
                && self.owner
                    == Some(DepositionOwner::MandatorySkin {
                        skin: ProcessSkinKind::TopSkin,
                    }));
        if !valid || (self.exposed && !exposable) {
            return Err(invalid(
                "deposition role disagrees with immutable construction ownership",
            ));
        }
        if let Some(DepositionOwner::RegionalSkinBridge { .. }) = self.owner {
            if self.kind != DepositionKind::Bridge || self.points_mm.len() != 3 {
                return Err(invalid(
                    "mixed skin bridge requires one three-point continuous Bridge",
                ));
            }
            let points = [
                program_coordinates::project_xyz6_point_mm(self.points_mm[0])?,
                program_coordinates::project_xyz6_point_mm(self.points_mm[1])?,
                program_coordinates::project_xyz6_point_mm(self.points_mm[2])?,
            ];
            let along = if points.iter().all(|p| p[0] == points[0][0]) {
                1
            } else if points.iter().all(|p| p[1] == points[0][1]) {
                0
            } else {
                return Err(invalid(
                    "mixed skin bridge must be one straight emitted row",
                ));
            };
            if !(points[0][along].min(points[2][along]) < points[1][along]
                && points[1][along] < points[0][along].max(points[2][along]))
            {
                return Err(invalid(
                    "mixed skin bridge transition must be strictly interior at XYZ6",
                ));
            }
        }
        Ok(())
    }
}
/// Regional owners are addressed by a u16 `region_index`; that width is the
/// region limit. Geometry within a region (polygons, holes, points) is
/// bounded by [`MAX_PLAN_COUNT`] and the working set, not by this.
pub const MAX_PROCESS_REGIONS: usize = 1 << 16;
/// Contributions scale with placed occurrences; their count is bounded by
/// the bundle bytes, not a fixed ceiling.
pub const MAX_PROCESS_REGION_CONTRIBUTIONS: usize = MAX_PLAN_COUNT;

#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProcessRegionContribution {
    pub occurrence_id: OccurrenceId,
    pub definition_id: DefinitionId,
    pub provenance: Option<crate::process::ProcessProvenance>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProcessRegionCoverage {
    #[serde(deserialize_with = "required_option")]
    pub material_domain: Option<MaterialDomainRef>,
    #[serde(deserialize_with = "required_option")]
    pub functional_solid_zone: Option<u8>,
    pub area_mm2: f64,
    pub fraction: f64,
    #[serde(deserialize_with = "process_contributions")]
    pub contributions: Vec<ProcessRegionContribution>,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProcessRegionStatus {
    Applied,
    NoEligibleInterior,
    NoDensityChange,
}
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProcessRegionResolution {
    pub occurrence_id: OccurrenceId,
    pub definition_id: DefinitionId,
    pub provenance: crate::process::ProcessProvenance,
    pub status: ProcessRegionStatus,
}
fn process_resolution<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Vec<ProcessRegionResolution>, D::Error> {
    bounded_vec::<D, _, MAX_PROCESS_REGIONS>(d)
}
fn validate_process_resolution(
    records: &[ProcessRegionResolution],
) -> Result<(), ManufacturingError> {
    if records.len() > MAX_PROCESS_REGIONS {
        return Err(resource("process resolution limit exceeded"));
    }
    let mut identities = BTreeSet::new();
    for record in records {
        if !identities.insert((
            record.occurrence_id,
            record.provenance.layer_id,
            record.provenance.operation_id,
        )) {
            return Err(invalid("duplicate process region resolution"));
        }
    }
    Ok(())
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProcessSkinKind {
    BottomSkin,
    TopSkin,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProcessEndpointBond {
    Wall {
        wall_segment_mm: [[f64; 2]; 2],
    },
    Skin {
        skin_kind: ProcessSkinKind,
        process_kind: DepositionKind,
        skin_segment_mm: [[f64; 2]; 2],
        wall_segment_mm: [[f64; 2]; 2],
    },
}

/// Reserved separator material and its actual build-frame XY deposition.
#[derive(Debug, Clone, Serialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProcessInterfaceCoverage {
    pub occurrence_id: OccurrenceId,
    pub definition_id: DefinitionId,
    pub provenance: crate::process::ProcessProvenance,
    pub region_indices: [u16; 2],
    pub axis: u8,
    pub coordinate_mm: f64,
    pub thickness_mm: f64,
    pub bonding_overlap_mm: f64,
    pub area_mm2: f64,
    pub centerlines_mm: Vec<[[f64; 2]; 2]>,
    pub endpoint_bonds: Vec<[ProcessEndpointBond; 2]>,
}
#[derive(Deserialize)]
#[serde(remote = "ProcessInterfaceCoverage", deny_unknown_fields)]
struct RawProcessInterfaceCoverage {
    occurrence_id: OccurrenceId,
    definition_id: DefinitionId,
    provenance: crate::process::ProcessProvenance,
    region_indices: [u16; 2],
    axis: u8,
    coordinate_mm: f64,
    thickness_mm: f64,
    bonding_overlap_mm: f64,
    area_mm2: f64,
    #[serde(deserialize_with = "interface_centerlines")]
    centerlines_mm: Vec<[[f64; 2]; 2]>,
    #[serde(deserialize_with = "interface_bonds")]
    endpoint_bonds: Vec<[ProcessEndpointBond; 2]>,
}
fn interface_bonds<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Vec<[ProcessEndpointBond; 2]>, D::Error> {
    bounded_vec::<D, _, { MAX_PLAN_COUNT }>(d)
}
fn interface_centerlines<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Vec<[[f64; 2]; 2]>, D::Error> {
    struct Centerlines;
    impl<'de> serde::de::Visitor<'de> for Centerlines {
        type Value = Vec<[[f64; 2]; 2]>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("at most 100000 separator centerlines")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            let mut lines = Vec::new();
            let limit = MAX_PLAN_COUNT;
            while lines.len() < limit {
                let Some(line) = seq.next_element()? else {
                    return Ok(lines);
                };
                if lines.len() == lines.capacity() {
                    lines.reserve_exact(lines.capacity().max(4).min(limit - lines.len()));
                }
                lines.push(line);
            }
            if seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
                return Err(serde::de::Error::custom(
                    "separator centerline limit exceeded",
                ));
            }
            Ok(lines)
        }
    }
    d.deserialize_seq(Centerlines)
}
impl<'de> Deserialize<'de> for ProcessInterfaceCoverage {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let value = RawProcessInterfaceCoverage::deserialize(d)?;
        value.validate().map_err(serde::de::Error::custom)?;
        Ok(value)
    }
}
impl ProcessInterfaceCoverage {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        positive(&[self.thickness_mm, self.bonding_overlap_mm, self.area_mm2])?;
        if self.axis > 1
            || !self.coordinate_mm.is_finite()
            || self.bonding_overlap_mm != self.thickness_mm / 2.0
            || self.centerlines_mm.is_empty()
        {
            return Err(invalid("invalid separator interface dimensions or axis"));
        }
        if self.centerlines_mm.capacity() > MAX_PLAN_COUNT {
            return Err(resource("separator centerline allocation limit exceeded"));
        }
        if self.endpoint_bonds.len() != self.centerlines_mm.len()
            || self.endpoint_bonds.capacity() > MAX_PLAN_COUNT
        {
            return Err(invalid(
                "separator endpoints require one bounded actual bond witness each",
            ));
        }
        for bond in self.endpoint_bonds.iter().flatten() {
            let (wall, skin) = match bond {
                ProcessEndpointBond::Wall { wall_segment_mm } => (wall_segment_mm, None),
                ProcessEndpointBond::Skin {
                    skin_kind,
                    process_kind,
                    skin_segment_mm,
                    wall_segment_mm,
                } => {
                    let original = match skin_kind {
                        ProcessSkinKind::BottomSkin => DepositionKind::BottomSkin,
                        ProcessSkinKind::TopSkin => DepositionKind::TopSkin,
                    };
                    if *process_kind != original && *process_kind != DepositionKind::Bridge {
                        return Err(invalid(
                            "skin bond requires its original skin role or actual Bridge",
                        ));
                    }
                    (wall_segment_mm, Some(skin_segment_mm))
                }
            };
            for line in std::iter::once(wall).chain(skin) {
                if line[0] == line[1] || line.iter().flatten().any(|v| !v.is_finite()) {
                    return Err(invalid(
                        "separator bond witness has invalid actual stroke coordinates",
                    ));
                }
            }
        }
        let axis = self.axis as usize;
        for line in &self.centerlines_mm {
            if line.iter().flatten().any(|v| !v.is_finite())
                || line[0] == line[1]
                || line[0][axis] != line[1][axis]
                || line[0][axis] != self.coordinate_mm
                || !(line[0][1 - axis] - line[1][1 - axis]).is_finite()
            {
                return Err(invalid("invalid separator interface centerline"));
            }
        }
        Ok(())
    }
}
fn process_interfaces<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Vec<ProcessInterfaceCoverage>, D::Error> {
    struct Interfaces;
    impl<'de> serde::de::Visitor<'de> for Interfaces {
        type Value = Vec<ProcessInterfaceCoverage>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("at most 256 interfaces and 100000 separator centerlines")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            let mut interfaces = Vec::new();
            let mut count = 0usize;
            while interfaces.len() < MAX_PROCESS_REGIONS {
                let Some(interface) = seq.next_element::<ProcessInterfaceCoverage>()? else {
                    return Ok(interfaces);
                };
                count += interface.centerlines_mm.len();
                if count > MAX_PLAN_COUNT {
                    return Err(serde::de::Error::custom(
                        "separator centerline limit exceeded",
                    ));
                }
                interfaces.reserve_exact(1);
                interfaces.push(interface);
            }
            if seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
                return Err(serde::de::Error::custom(
                    "separator interface limit exceeded",
                ));
            }
            Ok(interfaces)
        }
    }
    d.deserialize_seq(Interfaces)
}

struct ProcessContributionsSeed<'a>(&'a mut usize);
impl<'de> serde::de::DeserializeSeed<'de> for ProcessContributionsSeed<'_> {
    type Value = Vec<ProcessRegionContribution>;
    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_seq(self)
    }
}
impl<'de> serde::de::Visitor<'de> for ProcessContributionsSeed<'_> {
    type Value = Vec<ProcessRegionContribution>;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("process contributions within the cumulative coverage budget")
    }
    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut contributions = Vec::new();
        while *self.0 > 0 {
            match seq.next_element()? {
                Some(contribution) => {
                    *self.0 -= 1;
                    contributions.reserve_exact(1);
                    contributions.push(contribution);
                }
                None => return Ok(contributions),
            }
        }
        if seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
            return Err(serde::de::Error::custom(
                "process contribution limit exceeded",
            ));
        }
        Ok(contributions)
    }
}
fn process_contributions<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Vec<ProcessRegionContribution>, D::Error> {
    let mut remaining = MAX_PROCESS_REGION_CONTRIBUTIONS;
    serde::de::DeserializeSeed::deserialize(ProcessContributionsSeed(&mut remaining), d)
}

#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum ProcessRegionField {
    MaterialDomain,
    FunctionalSolidZone,
    AreaMm2,
    Fraction,
    Contributions,
}
struct ProcessRegionSeed<'a>(&'a mut usize);
impl<'de> serde::de::DeserializeSeed<'de> for ProcessRegionSeed<'_> {
    type Value = ProcessRegionCoverage;
    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_struct(
            "ProcessRegionCoverage",
            &[
                "material_domain",
                "functional_solid_zone",
                "area_mm2",
                "fraction",
                "contributions",
            ],
            self,
        )
    }
}
impl<'de> serde::de::Visitor<'de> for ProcessRegionSeed<'_> {
    type Value = ProcessRegionCoverage;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a process region with bounded contributions")
    }
    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut material_domain = None;
        let mut functional_solid_zone = None;
        let mut area_mm2 = None;
        let mut fraction = None;
        let mut contributions = None;
        while let Some(field) = map.next_key::<ProcessRegionField>()? {
            match field {
                ProcessRegionField::MaterialDomain => {
                    if material_domain.is_some() {
                        return Err(serde::de::Error::duplicate_field("material_domain"));
                    }
                    material_domain = Some(map.next_value()?);
                }
                ProcessRegionField::FunctionalSolidZone => {
                    if functional_solid_zone.is_some() {
                        return Err(serde::de::Error::duplicate_field("functional_solid_zone"));
                    }
                    functional_solid_zone = Some(map.next_value()?);
                }
                ProcessRegionField::AreaMm2 => {
                    if area_mm2.is_some() {
                        return Err(serde::de::Error::duplicate_field("area_mm2"));
                    }
                    area_mm2 = Some(map.next_value()?);
                }
                ProcessRegionField::Fraction => {
                    if fraction.is_some() {
                        return Err(serde::de::Error::duplicate_field("fraction"));
                    }
                    fraction = Some(map.next_value()?);
                }
                ProcessRegionField::Contributions => {
                    if contributions.is_some() {
                        return Err(serde::de::Error::duplicate_field("contributions"));
                    }
                    contributions =
                        Some(map.next_value_seed(ProcessContributionsSeed(&mut *self.0))?);
                }
            }
        }
        Ok(ProcessRegionCoverage {
            functional_solid_zone: functional_solid_zone
                .ok_or_else(|| serde::de::Error::missing_field("functional_solid_zone"))?,
            material_domain: material_domain
                .ok_or_else(|| serde::de::Error::missing_field("material_domain"))?,
            area_mm2: area_mm2.ok_or_else(|| serde::de::Error::missing_field("area_mm2"))?,
            fraction: fraction.ok_or_else(|| serde::de::Error::missing_field("fraction"))?,
            contributions: contributions
                .ok_or_else(|| serde::de::Error::missing_field("contributions"))?,
        })
    }
}
fn process_regions<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Vec<ProcessRegionCoverage>, D::Error> {
    struct Regions;
    impl<'de> serde::de::Visitor<'de> for Regions {
        type Value = Vec<ProcessRegionCoverage>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("process regions addressable by a u16 region index")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            let mut regions = Vec::new();
            let mut remaining = MAX_PROCESS_REGION_CONTRIBUTIONS;
            while regions.len() < MAX_PROCESS_REGIONS {
                match seq.next_element_seed(ProcessRegionSeed(&mut remaining))? {
                    Some(region) => regions.push(region),
                    None => return Ok(regions),
                }
            }
            if seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
                return Err(serde::de::Error::custom("process region limit exceeded"));
            }
            Ok(regions)
        }
    }
    d.deserialize_seq(Regions)
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PlanarRegionCoverage {
    pub section_area_mm2: f64,
    pub source_section_area_mm2: f64,
    pub surface_added_area_mm2: f64,
    pub wall_area_mm2: f64,
    pub bottom_skin_area_mm2: f64,
    pub top_skin_area_mm2: f64,
    pub solid_interior_area_mm2: f64,
    pub sparse_interior_area_mm2: f64,
    pub intentional_void_area_mm2: f64,
    pub protected_hole_area_mm2: f64,
    pub nominal_deposition_volume_mm3: f64,
    /// Area-equivalent of actual nominal support volume divided by true layer
    /// height. Includes flow and overlap; not the proposed domain or its union.
    pub support_area_mm2: f64,
    pub support_nominal_deposition_volume_mm3: f64,
    /// Largest unresolved actual object-deposition span after final support
    /// and bridge construction. Zero when all actual spans pass the declared
    /// anchor/bridge rules; not a physical printability or collision claim.
    pub unsupported_overhang_mm: f64,
    /// Bounding box in build-plate coordinates of the worst unsupported overhang
    /// span on this layer when `unsupported_overhang_mm > 0.0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsupported_overhang_bounds_mm: Option<AabbMm>,
    /// Optional support-wall length omitted for minimum-command fitting or
    /// missing actual lower/contact roots. Zero otherwise.
    pub support_omitted_wall_mm: f64,
    /// Wall bead length widened to the narrowest admitted bead over a feature
    /// thinner than it but at least the minimum feature (a quarter nozzle).
    /// The bead deposits beyond the source boundary there. Zero otherwise.
    pub thin_widened_mm: f64,
    /// Section area of features thinner than the minimum feature, left
    /// unprinted on this layer. Zero otherwise.
    pub thin_omitted_area_mm2: f64,
    #[serde(deserialize_with = "process_regions")]
    pub process_regions: Vec<ProcessRegionCoverage>,
    #[serde(deserialize_with = "process_interfaces")]
    pub process_interfaces: Vec<ProcessInterfaceCoverage>,
    pub separator_area_mm2: f64,
    #[serde(deserialize_with = "diaphragm::process_diaphragms")]
    pub process_diaphragms: Vec<ProcessDiaphragmCoverage>,
    pub diaphragm_area_mm2: f64,
    #[serde(deserialize_with = "diaphragm::skin_bridge_domains")]
    pub skin_bridge_domains: Vec<SkinBridgeDomain>,
    #[serde(deserialize_with = "web_roof::domains")]
    pub web_roof_domains: Vec<WebRoofDomain>,
}
impl PlanarRegionCoverage {
    pub fn validate(&self, recipe: &PlanarPrintRecipe) -> Result<(), ManufacturingError> {
        if self.web_roof_domains.len() > MAX_PROCESS_REGIONS
            || (!matches!(recipe.sparse_infill, SparseInfillPolicy::WebRoof { .. })
                && !self.web_roof_domains.is_empty())
        {
            return Err(invalid("web + roof classified domain ownership is invalid"));
        }
        for (index, domain) in self.web_roof_domains.iter().enumerate() {
            domain.validate()?;
            if usize::from(domain.region_index) >= self.process_regions.len()
                || self.web_roof_domains[..index]
                    .iter()
                    .any(|other| other.region_index == domain.region_index)
                || self
                    .process_regions
                    .get(usize::from(domain.region_index))
                    .is_none_or(|r| r.fraction <= 0.0 || r.fraction >= 1.0 || r.area_mm2 <= 0.0)
            {
                return Err(invalid(
                    "web + roof classified domain has missing or repeated owner",
                ));
            }
        }
        if matches!(recipe.sparse_infill, SparseInfillPolicy::WebRoof { .. }) {
            for (index, region) in self.process_regions.iter().enumerate() {
                if region.fraction > 0.0
                    && region.fraction < 1.0
                    && region.area_mm2 > 0.0
                    && !self
                        .web_roof_domains
                        .iter()
                        .any(|d| usize::from(d.region_index) == index)
                {
                    return Err(invalid("web + roof lacks a classified sparse domain"));
                }
            }
        }
        if self.skin_bridge_domains.len() > MAX_PROCESS_REGIONS {
            return Err(resource("mixed skin bridge domain limit exceeded"));
        }
        for (index, domain) in self.skin_bridge_domains.iter().enumerate() {
            domain.validate()?;
            if usize::from(domain.region_index) >= self.process_regions.len()
                || self.skin_bridge_domains[..index].iter().any(|other| {
                    other.region_index == domain.region_index && other.skin == domain.skin
                })
            {
                return Err(invalid(
                    "mixed skin bridge domain has missing or repeated regional ownership",
                ));
            }
        }
        if self.process_regions.len() > MAX_PROCESS_REGIONS
            || self.process_regions.capacity() > MAX_PROCESS_REGIONS
        {
            return Err(resource("process region allocation limit exceeded"));
        }
        if self.process_interfaces.capacity() > MAX_PROCESS_REGIONS {
            return Err(resource("separator interface allocation limit exceeded"));
        }
        let mut separator = 0.0;
        let mut centerline_capacity = 0usize;
        for interface in &self.process_interfaces {
            interface.validate()?;
            if interface.thickness_mm != recipe.bead_width_mm {
                return Err(invalid(
                    "separator thickness must equal the declared bead width",
                ));
            }
            if interface.region_indices[0] == interface.region_indices[1] {
                return Err(invalid("separator repeats its regional owner"));
            }
            for index in interface.region_indices {
                let region = self
                    .process_regions
                    .get(usize::from(index))
                    .ok_or_else(|| invalid("separator regional owner is outside layer coverage"))?;
                if !region.contributions.iter().any(|c| {
                    c.occurrence_id == interface.occurrence_id
                        && c.definition_id == interface.definition_id
                }) {
                    return Err(invalid(
                        "separator regional owner belongs to another occurrence",
                    ));
                }
            }
            separator += interface.area_mm2;
            centerline_capacity = centerline_capacity
                .checked_add(interface.centerlines_mm.capacity())
                .ok_or_else(|| resource("separator centerline allocation overflow"))?;
        }
        if centerline_capacity > MAX_PLAN_COUNT {
            return Err(resource("separator centerline allocation limit exceeded"));
        }
        if self.process_diaphragms.capacity() > MAX_PROCESS_REGIONS {
            return Err(resource("diaphragm coverage allocation limit exceeded"));
        }
        let mut diaphragm = 0.0;
        let mut plate_owners = BTreeSet::new();
        for plate in &self.process_diaphragms {
            plate.validate()?;
            let region = self
                .process_regions
                .get(usize::from(plate.region_index))
                .ok_or_else(|| invalid("diaphragm owner is outside layer coverage"))?;
            if !plate_owners.insert(plate.region_index)
                || region.fraction != 1.0
                || region.area_mm2 != plate.area_mm2
                || region.contributions.len() != 1
                || region.contributions[0].occurrence_id != plate.occurrence_id
                || region.contributions[0].definition_id != plate.definition_id
                || region.contributions[0].provenance != Some(plate.provenance)
            {
                return Err(invalid(
                    "permanent diaphragm lacks its unique exact construction region",
                ));
            }
            diaphragm += plate.area_mm2;
        }
        let mut contribution_capacity = 0usize;
        let mut solid = 0.0;
        let mut sparse = 0.0;
        let mut void = 0.0;
        for (index, region) in self.process_regions.iter().enumerate() {
            contribution_capacity = contribution_capacity
                .checked_add(region.contributions.capacity())
                .ok_or_else(|| resource("process contribution allocation overflow"))?;
            if contribution_capacity > MAX_PROCESS_REGION_CONTRIBUTIONS {
                return Err(resource("process contribution allocation limit exceeded"));
            }
            if !region.area_mm2.is_finite()
                || region.area_mm2 <= 0.0
                || !region.fraction.is_finite()
                || region.fraction < 0.0
                || region.fraction > 1.0
                || region.functional_solid_zone.is_some_and(|zone| {
                    usize::from(zone) >= MAX_FUNCTIONAL_BASE_SOLID_ZONES
                        || region.fraction != 1.0
                        || !region.material_domain.is_some_and(|reference| {
                            reference.role == MaterialConstructionRole::FunctionalBase
                        })
                })
                || (region.contributions.is_empty()
                    && region.fraction != recipe.infill_fraction
                    && !(region.fraction == 1.0
                        && region
                            .material_domain
                            .is_some_and(|r| r.role != MaterialConstructionRole::Core)))
            {
                return Err(invalid("invalid process region domain or fraction"));
            }
            let mut contributors = BTreeSet::new();
            for contribution in &region.contributions {
                if !contributors.insert(contribution.occurrence_id) {
                    return Err(invalid("duplicate process region occurrence contribution"));
                }
            }
            if plate_owners.contains(&(index as u16)) {
                // Permanent construction is not an authored sparse-fraction override.
            } else if region.fraction == 1.0 {
                solid += region.area_mm2;
            } else {
                sparse += region.area_mm2;
            }
            void += region.area_mm2 * (1.0 - region.fraction);
        }
        let values = [
            self.section_area_mm2,
            self.source_section_area_mm2,
            self.surface_added_area_mm2,
            self.wall_area_mm2,
            self.separator_area_mm2,
            self.diaphragm_area_mm2,
            self.bottom_skin_area_mm2,
            self.top_skin_area_mm2,
            self.solid_interior_area_mm2,
            self.sparse_interior_area_mm2,
            self.intentional_void_area_mm2,
            self.protected_hole_area_mm2,
            self.nominal_deposition_volume_mm3,
            self.support_area_mm2,
            self.support_nominal_deposition_volume_mm3,
            self.unsupported_overhang_mm,
            self.support_omitted_wall_mm,
            self.thin_widened_mm,
            self.thin_omitted_area_mm2,
        ];
        let partition = self.wall_area_mm2
            + self.bottom_skin_area_mm2
            + self.top_skin_area_mm2
            + self.solid_interior_area_mm2
            + self.sparse_interior_area_mm2
            + self.separator_area_mm2
            + self.diaphragm_area_mm2;
        let tolerance = 1e-7 * self.section_area_mm2.max(1.0);
        if values.iter().any(|v| !v.is_finite() || *v < 0.0)
            || (self.section_area_mm2 - self.source_section_area_mm2 - self.surface_added_area_mm2)
                .abs()
                > tolerance
            || (self.section_area_mm2 == 0.0
                && (self.nominal_deposition_volume_mm3 != 0.0
                    || self.source_section_area_mm2 != 0.0
                    || self.surface_added_area_mm2 != 0.0
                    || !self.process_regions.is_empty()
                    || !self.process_interfaces.is_empty()
                    || partition != 0.0
                    || self.protected_hole_area_mm2 != 0.0
                    || self.intentional_void_area_mm2 != 0.0))
            || (self.support_area_mm2 == 0.0) != (self.support_nominal_deposition_volume_mm3 == 0.0)
            || (matches!(recipe.supports, SupportPolicy::Disabled)
                && (self.support_area_mm2 != 0.0
                    || self.support_nominal_deposition_volume_mm3 != 0.0
                    || self.support_omitted_wall_mm != 0.0))
            || !solid.is_finite()
            || !sparse.is_finite()
            || !void.is_finite()
            || !partition.is_finite()
            || !separator.is_finite()
            || (separator == 0.0) != (self.separator_area_mm2 == 0.0)
            || (self.separator_area_mm2 - separator).abs() > tolerance
            || !diaphragm.is_finite()
            || (self.diaphragm_area_mm2 - diaphragm).abs() > tolerance
            || (solid == 0.0) != (self.solid_interior_area_mm2 == 0.0)
            || (sparse == 0.0) != (self.sparse_interior_area_mm2 == 0.0)
            || (void == 0.0) != (self.intentional_void_area_mm2 == 0.0)
            || (partition - self.section_area_mm2).abs() > tolerance
            || (self.solid_interior_area_mm2 - solid).abs() > tolerance
            || (self.sparse_interior_area_mm2 - sparse).abs() > tolerance
            || (self.intentional_void_area_mm2 - void).abs() > tolerance
            || (self.unsupported_overhang_mm == 0.0
                && self.unsupported_overhang_bounds_mm.is_some())
        {
            return Err(invalid("invalid planar region ownership accounting"));
        }
        if let Some(bounds) = self.unsupported_overhang_bounds_mm {
            bounds
                .validate()
                .map_err(|_| invalid("invalid unsupported overhang bounds"))?;
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PrintLayer {
    pub index: u32,
    /// Nominal course this layer belongs to, numbered bottom-up from zero.
    /// Each base-schedule layer is one course; a refinement split divides a
    /// course into thinner layers that keep it. Alternating hatch axes follow
    /// [`hatch_alternation_keys`], derived from courses, so a split never
    /// re-phases the layers above it. One course never exceeds one admissible
    /// layer.
    pub hatch_course: u32,
    pub z_mm: f64,
    pub lower_z_mm: f64,
    pub height_mm: f64,
    pub section_z_mm: f64,
    #[serde(serialize_with = "columns::paths", deserialize_with = "paths")]
    pub paths: Vec<DepositionPath>,
    pub region_coverage: PlanarRegionCoverage,
    /// Source-owned minimum-length realization, distinct from skin classification
    /// and independently qualified Bridge/permanent-interface construction.
    #[serde(deserialize_with = "diaphragm::skin_command_fits")]
    pub skin_command_fits: Vec<SkinCommandFitDomain>,
}
/// Alternation key of every layer: its position in the printed order, so
/// every layer crosses the layers directly below and above it, including
/// inside runs where a hatch course was split into thinner layers.
pub fn hatch_alternation_keys(layers: &[PrintLayer]) -> Vec<u32> {
    (0..layers.len())
        .map(|index| u32::try_from(index).unwrap_or(u32::MAX))
        .collect()
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SkinCoverageScope {
    ScheduledMaterialDistance,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SupportClearanceScope {
    ContinuousTargetOuterOccupancy,
}
/// Partition of accepted scheduled layers by actual source-union evidence.
/// Owned critical contributions count unique original-occurrence/slab captures,
/// including endpoint strata and transition collars, never faces or attempts.
#[derive(Debug, Clone, Copy, Serialize, TS, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct NativeFeatureCoverageSummary {
    pub disjoint_source_layer_count: u32,
    pub invariant_source_union_layer_count: u32,
    pub native_interface_complex_layer_count: u32,
    pub owned_critical_slab_count: u32,
}
#[derive(Deserialize)]
#[serde(remote = "NativeFeatureCoverageSummary", deny_unknown_fields)]
struct RawNativeFeatureCoverageSummary {
    disjoint_source_layer_count: u32,
    invariant_source_union_layer_count: u32,
    native_interface_complex_layer_count: u32,
    owned_critical_slab_count: u32,
}
impl<'de> Deserialize<'de> for NativeFeatureCoverageSummary {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = RawNativeFeatureCoverageSummary::deserialize(deserializer)?;
        value.validate().map_err(serde::de::Error::custom)?;
        Ok(value)
    }
}
impl NativeFeatureCoverageSummary {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        let layers = self
            .disjoint_source_layer_count
            .checked_add(self.invariant_source_union_layer_count)
            .and_then(|count| count.checked_add(self.native_interface_complex_layer_count))
            .ok_or_else(|| invalid("source feature layer count overflow"))?;
        if layers == 0 && self.owned_critical_slab_count != 0 {
            return Err(invalid("invalid native source feature coverage counts"));
        }
        Ok(())
    }
}
/// Actual occurrence query/slab proof and scheduled material coverage, not a
/// generic all-Z varying-overlap or emitted physical union-boundary certificate.
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct NativeGeometryCoverageSummary {
    pub requested_shape_error_mm: f64,
    pub achieved_shape_error_mm: f64,
    pub height_analysis_count: u32,
    /// Accepted original-occurrence/slab evidence captures, including endpoint ownership.
    /// One certified invariant slab may cover several scheduled layers. Every
    /// accepted slab captures every original occurrence, including inactive ones.
    pub slab_count: u32,
    pub certified_layer_count: u32,
    pub event_count: u32,
    pub geometry_work: u64,
    /// Feature heights closer than this were scheduled as one height: the
    /// printer's Z motion resolution, below which no command differs.
    pub height_merge_mm: f64,
    pub evidence: PreflightEvidence,
    pub source_feature_coverage: NativeFeatureCoverageSummary,
    pub skin_coverage: SkinCoverageScope,
    pub support_clearance: SupportClearanceScope,
}
impl NativeGeometryCoverageSummary {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        positive(&[self.requested_shape_error_mm])?;
        if !(self.height_merge_mm > 0.0 && self.height_merge_mm <= MAX_MOTION_RESOLUTION_MM) {
            return Err(invalid("height merge must be a declared motion resolution"));
        }
        if !self.achieved_shape_error_mm.is_finite()
            || self.achieved_shape_error_mm < 0.0
            || self.achieved_shape_error_mm > self.requested_shape_error_mm
            || self.certified_layer_count == 0
            || (self.geometry_work == 0 && self.evidence == PreflightEvidence::Certified)
            || !matches!(
                self.evidence,
                PreflightEvidence::Certified | PreflightEvidence::Tolerant
            )
        {
            return Err(invalid("invalid native geometry coverage summary"));
        }
        self.source_feature_coverage.validate()?;
        let feature_layers = self
            .source_feature_coverage
            .disjoint_source_layer_count
            .checked_add(
                self.source_feature_coverage
                    .invariant_source_union_layer_count,
            )
            .and_then(|count| {
                count.checked_add(
                    self.source_feature_coverage
                        .native_interface_complex_layer_count,
                )
            })
            .ok_or_else(|| invalid("source feature layer count overflow"))?;
        let expected_features = match self.evidence {
            PreflightEvidence::Certified => {
                if self.height_analysis_count == 0
                    || self.slab_count < self.height_analysis_count
                    || u64::from(self.slab_count)
                        > u64::from(self.height_analysis_count)
                            * u64::from(self.certified_layer_count)
                {
                    return Err(invalid(
                        "certified geometry requires complete native captures",
                    ));
                }
                self.certified_layer_count
            }
            PreflightEvidence::Tolerant => {
                if self.height_analysis_count != 0 || self.slab_count != 0 {
                    return Err(invalid("tolerant geometry cannot claim native captures"));
                }
                0
            }
            _ => return Err(invalid("invalid native geometry evidence")),
        };
        if feature_layers != expected_features
            || self.source_feature_coverage.owned_critical_slab_count > self.slab_count
        {
            return Err(invalid(
                "native source feature coverage does not match accepted layers/slab captures",
            ));
        }
        Ok(())
    }
}
pub const MAX_SPARSE_BANDS: usize = MAX_PLAN_COUNT;
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SparseBandVeto {
    ProcessHeight,
    MandatoryNeighborhood,
    ChangingDomain,
    MissingLowerAnchor,
    UnsupportedLanding,
    FlowLimit,
    InterfaceBond,
    NominalDose,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SparseBandDisposition {
    Combined,
    RetainedFine { reason: SparseBandVeto },
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SparseBandDecision {
    pub first_layer: u32,
    pub last_layer: u32,
    #[serde(deserialize_with = "required_band_owner")]
    pub owner: Option<DepositionOwner>,
    pub disposition: SparseBandDisposition,
    /// Complete coarse rows aligned with an explicitly retained fine landing.
    pub landing_aligned: bool,
}
fn required_band_owner<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<DepositionOwner>, D::Error> {
    Option::<DepositionOwner>::deserialize(d)
}
fn sparse_bands<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Vec<SparseBandDecision>, D::Error> {
    bounded_vec::<
        D,
        _,
        { MAX_MANUFACTURING_BUNDLE_BYTES as usize / std::mem::size_of::<SparseBandDecision>() },
    >(d)
}

fn routing_tool_orders<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<[u8; 2]>, D::Error> {
    bounded_vec::<D, _, { MAX_PLAN_COUNT }>(d)
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct NormalizedPrintPlan {
    /// Both mandatory service groups per actual layer for the bounded dual route.
    /// Single-tool plans retain an empty table. Entries are permutations of 0,1.
    #[serde(deserialize_with = "routing_tool_orders")]
    pub routing_tool_orders: Vec<[u8; 2]>,
    #[serde(deserialize_with = "required_option")]
    pub interior_selection: Option<Arc<InteriorSelection>>,
    #[serde(deserialize_with = "required_option")]
    pub functional_material_frame: Option<FunctionalMaterialFrame>,
    #[serde(deserialize_with = "construction::frames")]
    pub material_frames: Vec<SurfaceColorFrame>,
    #[serde(deserialize_with = "construction::material_domains")]
    pub material_domains: Vec<ResolvedMaterialDomain>,
    pub schema_version: u32,
    #[serde(deserialize_with = "layers")]
    pub layers: Vec<PrintLayer>,
    pub sampling_tolerance_mm: f64,
    pub surface_tolerance_mm: f64,
    pub offset_tolerance_mm: f64,
    pub layer_quantization_mm: f64,
    /// Support grid cell edge in XYZ6 units; [`SUPPORT_GRID_CELL_XYZ6`].
    pub support_grid_cell_xyz6: u32,
    #[serde(deserialize_with = "resolution::records")]
    pub surface_resolution: Vec<SurfaceResolution>,
    pub native_geometry: NativeGeometryCoverageSummary,
    #[serde(deserialize_with = "process_resolution")]
    pub process_resolution: Vec<ProcessRegionResolution>,
    #[serde(deserialize_with = "sparse_bands")]
    pub sparse_bands: Vec<SparseBandDecision>,
    pub adhesion: AdhesionSummary,
    /// World-space cosmetic no-seam face zones derived from `CosmeticNoSeam`
    /// BREP face rules; evaluated per loop by both `schedule.rs` and `verifier`.
    #[serde(deserialize_with = "face_rules::deserialize_seam_avoid_zones")]
    pub resolved_seam_avoid_zones: Vec<SeamAvoidZone>,
    /// Derived columnar `PlanArena` populated from `SPMB v2` or planner output.
    #[serde(skip)]
    #[ts(skip)]
    pub arena: CachedPlanArena,
}
/// The first layer's skirt and brim as planned: closed path counts equal to
/// the first layer's Skirt and Brim paths, and the requested loops left out
/// because they would leave the build envelope.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AdhesionSummary {
    pub skirt_paths: u32,
    pub skirt_loops_outside_envelope: u32,
    /// First-layer islands the brim surrounds; zero when no brim was planned.
    pub brim_islands: u32,
    pub brim_paths: u32,
    pub brim_loops_outside_envelope: u32,
}
/// Conservative object XY ownership envelope, padded for command serialization.
pub type PrimeExclusionBoundsMm = [[f64; 2]; 2]; // [minimum XY, maximum XY]

/// Replay facts from the same independent plan validation pass.
pub struct ReplayPlanFacts<'intent> {
    pub prime_exclusion: Option<PrimeExclusionBoundsMm>,
    pub alternation: Vec<u32>,
    pub execution: Cow<'intent, ManufacturingIntent>,
}

fn prime_intersects_bounds(start: [f64; 3], end: [f64; 3], bounds: PrimeExclusionBoundsMm) -> bool {
    let mut enter = 0.0_f64;
    let mut leave = 1.0_f64;
    for axis in 0..2 {
        let delta = end[axis] - start[axis];
        if delta == 0.0 {
            if start[axis] < bounds[0][axis] || start[axis] > bounds[1][axis] {
                return false;
            }
        } else {
            let a = (bounds[0][axis] - start[axis]) / delta;
            let b = (bounds[1][axis] - start[axis]) / delta;
            enter = enter.max(a.min(b));
            leave = leave.min(a.max(b));
            if enter > leave {
                return false;
            }
        }
    }
    true // Tangency also violates the ownership exclusion.
}

impl NormalizedPrintPlan {
    /// Setup selects tool zero; later selections occur only when the scheduled
    /// group changes the active tool. Same-tool waste groups still execute.
    pub fn routing_selection_count(&self) -> u32 {
        if self.routing_tool_orders.is_empty() {
            return 0;
        }
        let mut active = 0;
        let mut selections = 1;
        for &tool in self.routing_tool_orders.iter().flatten() {
            if active != tool {
                selections += 1;
                active = tool;
            }
        }
        selections
    }

    /// Actual retained heap capacity of the distinct minimum-skin proof table.
    pub fn skin_command_fit_bytes(&self) -> Result<usize, ManufacturingError> {
        let mut bytes = 0usize;
        for layer in &self.layers {
            let records = layer
                .skin_command_fits
                .capacity()
                .checked_mul(std::mem::size_of::<SkinCommandFitDomain>())
                .ok_or_else(|| resource("skin fitting metadata byte overflow"))?;
            bytes = bytes
                .checked_add(records)
                .ok_or_else(|| resource("skin fitting metadata byte overflow"))?;
            for domain in &layer.skin_command_fits {
                bytes = bytes
                    .checked_add(domain.allocated_bytes())
                    .ok_or_else(|| resource("skin fitting metadata byte overflow"))?;
            }
        }
        Ok(bytes)
    }

    pub fn validate(&self, intent: &ManufacturingIntent) -> Result<(), ManufacturingError> {
        self.validate_for_replay(intent).map(|_| ())
    }
    /// Validate once and carry the derived state into actual-program replay.
    pub fn validate_for_replay<'intent>(
        &self,
        intent: &'intent ManufacturingIntent,
    ) -> Result<ReplayPlanFacts<'intent>, ManufacturingError> {
        intent.validate()?;
        if let Some(selection) = &self.interior_selection {
            selection.validate_for(intent)?;
        }
        let execution = self.execution_intent(intent)?;
        let intent = execution.as_ref();
        if self.schema_version != MANUFACTURING_SCHEMA_VERSION {
            return Err(invalid("unsupported plan schema"));
        }
        for pause in &intent.recipe.layer_pauses {
            if pause.layer_index as usize >= self.layers.len() {
                return Err(invalid(&format!(
                    "layer pause at layer {} exceeds planned layer count ({})",
                    pause.layer_index,
                    self.layers.len()
                )));
            }
        }
        let mut web_domain_bytes = 0usize;
        for layer in &self.layers {
            web_domain_bytes = web_domain_bytes
                .checked_add(
                    layer.region_coverage.web_roof_domains.capacity()
                        * std::mem::size_of::<WebRoofDomain>(),
                )
                .ok_or_else(|| resource("web + roof retained domain overflow"))?;
            for domain in &layer.region_coverage.web_roof_domains {
                web_domain_bytes = web_domain_bytes
                    .checked_add(domain.allocated_bytes())
                    .ok_or_else(|| resource("web + roof retained domain overflow"))?;
            }
            if web_domain_bytes > MAX_MANUFACTURING_BUNDLE_BYTES as usize {
                return Err(resource(
                    "web + roof retained domains exceed the bundle allowance",
                ));
            }
        }
        self.native_geometry.validate()?;
        construction::validate_material_domains(self, intent)?;
        diaphragm::validate_layers(&self.layers)?;
        if self.skin_command_fit_bytes()? > MAX_MANUFACTURING_BUNDLE_BYTES as usize {
            return Err(resource(
                "skin fitting metadata exceeds the bounded bundle allowance",
            ));
        }
        let mut fit_count = 0usize;
        for layer in &self.layers {
            if layer.skin_command_fits.len() > MAX_PROCESS_REGIONS {
                return Err(resource("skin fitting domain limit exceeded"));
            }
            for (index, domain) in layer.skin_command_fits.iter().enumerate() {
                domain.validate()?;
                if layer
                    .region_coverage
                    .process_regions
                    .get(usize::from(domain.region_index))
                    != Some(&domain.region)
                    || layer.skin_command_fits[..index].iter().any(|other| {
                        other.region_index == domain.region_index && other.skin == domain.skin
                    })
                {
                    return Err(invalid(
                        "skin fitting lost its unique captured effective region",
                    ));
                }
                fit_count = fit_count
                    .checked_add(domain.fits.len())
                    .ok_or_else(|| resource("skin fitting witness count overflow"))?;
                if fit_count > MAX_PLAN_COUNT {
                    return Err(resource("cumulative skin fitting witness limit exceeded"));
                }
                if domain.fits.iter().any(|fit| {
                    fit.required_mm
                        .iter()
                        .chain(&fit.fitted_mm)
                        .any(|point| point[2] != layer.z_mm)
                }) {
                    return Err(invalid("skin fitting witness has a different layer height"));
                }
            }
        }
        validate_process_resolution(&self.process_resolution)?;
        if self.process_resolution.capacity() > MAX_PROCESS_REGIONS {
            return Err(resource("process resolution allocation limit exceeded"));
        }
        for record in &self.process_resolution {
            let used = self.layers.iter().any(|layer| {
                layer.region_coverage.process_regions.iter().any(|region| {
                    region.contributions.iter().any(|contribution| {
                        contribution.occurrence_id == record.occurrence_id
                            && contribution.definition_id == record.definition_id
                            && contribution.provenance == Some(record.provenance)
                    })
                }) || layer
                    .region_coverage
                    .process_interfaces
                    .iter()
                    .any(|interface| {
                        interface.occurrence_id == record.occurrence_id
                            && interface.definition_id == record.definition_id
                            && interface.provenance == record.provenance
                    })
            });
            if (record.status == ProcessRegionStatus::Applied) != used {
                return Err(invalid(
                    "process region resolution disagrees with classified output",
                ));
            }
        }
        for interface in self
            .layers
            .iter()
            .flat_map(|layer| &layer.region_coverage.process_interfaces)
        {
            if !self.process_resolution.iter().any(|record| {
                record.occurrence_id == interface.occurrence_id
                    && record.definition_id == interface.definition_id
                    && record.provenance == interface.provenance
                    && record.status == ProcessRegionStatus::Applied
            }) {
                return Err(invalid(
                    "separator interface omits applied process resolution",
                ));
            }
        }
        if self.native_geometry.requested_shape_error_mm != intent.recipe.native_shape_error_mm() {
            return Err(invalid(
                "native geometry coverage does not bind recipe shape error",
            ));
        }
        if self.surface_resolution.len() > MAX_SURFACE_RESOLUTION_RECORDS
            || self.surface_resolution.capacity() > MAX_SURFACE_RESOLUTION_RECORDS
            || self.surface_resolution.capacity() * std::mem::size_of::<SurfaceResolution>()
                + self
                    .surface_resolution
                    .iter()
                    .map(|r| r.allocated_bytes() - std::mem::size_of::<SurfaceResolution>())
                    .sum::<usize>()
                > MAX_MANUFACTURING_BUNDLE_BYTES as usize
        {
            return Err(resource("surface resolution allocation budget exceeded"));
        }
        let mut resolution_ids = BTreeSet::new();
        for record in &self.surface_resolution {
            record.validate()?;
            if self
                .layers
                .get(record.layer_index as usize)
                .is_none_or(|layer| layer.index != record.layer_index)
                || !resolution_ids.insert((
                    record.layer_index,
                    record.occurrence_id,
                    record.surface_layer_id,
                    &record.face_id,
                    &record.image_hash,
                ))
            {
                return Err(invalid(
                    "surface resolution has duplicate or unknown plan attribution",
                ));
            }
        }
        SurfaceResolutionTotals::from_records(&self.surface_resolution).validate()?;
        positive(&[
            self.sampling_tolerance_mm,
            self.surface_tolerance_mm,
            self.offset_tolerance_mm,
            self.layer_quantization_mm,
        ])?;
        if self.surface_tolerance_mm > 0.001 {
            return Err(invalid("surface approximation bound exceeds 0.001 mm"));
        }
        if self.support_grid_cell_xyz6 != SUPPORT_GRID_CELL_XYZ6 {
            return Err(invalid(
                "support grid cell is not the recorded ADR012 support tolerance",
            ));
        }
        if self.layers.is_empty() {
            return Err(invalid("print plan is empty"));
        }
        if self.layers.len() > MAX_PLAN_COUNT {
            return Err(resource("print layer limit exceeded"));
        }
        if self.native_geometry.certified_layer_count as usize != self.layers.len() {
            return Err(invalid(
                "native geometry coverage does not bind scheduled layers",
            ));
        }
        if self.sparse_bands.len() > MAX_SPARSE_BANDS
            || self
                .sparse_bands
                .capacity()
                .checked_mul(std::mem::size_of::<SparseBandDecision>())
                .is_none_or(|bytes| bytes > MAX_MANUFACTURING_BUNDLE_BYTES as usize)
        {
            return Err(resource("sparse band allocation budget exceeded"));
        }
        let mut band_keys = BTreeSet::new();
        for band in &self.sparse_bands {
            let owner_key = match band.owner {
                Some(DepositionOwner::Regional { region_index }) => u32::from(region_index),
                None => u32::MAX,
                _ => return Err(invalid("sparse band cannot own mandatory skin")),
            };
            if band.first_layer > band.last_layer
                || band.last_layer as usize >= self.layers.len()
                || !band_keys.insert((band.first_layer, band.last_layer, owner_key))
            {
                return Err(invalid("invalid or duplicate sparse band association"));
            }
            let terminal = &self.layers[band.last_layer as usize];
            let region = match band.owner {
                Some(DepositionOwner::Regional { region_index }) => Some(
                    terminal
                        .region_coverage
                        .process_regions
                        .get(usize::from(region_index))
                        .ok_or_else(|| invalid("sparse band owner is outside terminal layer"))?,
                ),
                _ => None,
            };
            if band.disposition == SparseBandDisposition::Combined {
                let SparseInfillPolicy::CombineEligible { max_height_mm } =
                    intent.recipe.sparse_infill
                else {
                    return Err(invalid("fine policy cannot contain combined sparse bands"));
                };
                let neighborhood = band.first_layer.saturating_sub(1) as usize
                    ..=(band.last_layer as usize + 1).min(self.layers.len() - 1);
                if self.layers[neighborhood]
                    .iter()
                    .any(|layer| !layer.region_coverage.process_diaphragms.is_empty())
                {
                    return Err(invalid(
                        "combined sparse band crosses a permanent diaphragm or its fine neighborhood",
                    ));
                }
                let first = &self.layers[band.first_layer as usize];
                let physical = [first.lower_z_mm, terminal.z_mm];
                if band.first_layer == band.last_layer
                    || physical[1] - physical[0] > max_height_mm
                    || !terminal.paths.iter().any(|path| {
                        matches!(
                            path.kind,
                            DepositionKind::SparseFill | DepositionKind::Bridge
                        ) && path.owner == band.owner
                            && path.physical_z_mm == physical
                    })
                {
                    return Err(invalid(
                        "combined sparse band lacks its explicit terminal deposition",
                    ));
                }
                for layer in &self.layers[band.first_layer as usize..=band.last_layer as usize] {
                    if let Some(region) = region {
                        if !layer
                            .region_coverage
                            .process_regions
                            .iter()
                            .any(|candidate| {
                                candidate.fraction == region.fraction
                                    && candidate.contributions == region.contributions
                            })
                        {
                            return Err(invalid(
                                "combined sparse band changes effective source/profile",
                            ));
                        }
                    } else if !layer.region_coverage.process_regions.is_empty() {
                        return Err(invalid(
                            "unowned combined sparse band crosses regional ownership",
                        ));
                    }
                    for path in &layer.paths {
                        let same_owner = match (region, path.owner) {
                            (None, None) => true,
                            (Some(region), Some(DepositionOwner::Regional { region_index })) => {
                                layer
                                    .region_coverage
                                    .process_regions
                                    .get(usize::from(region_index))
                                    .is_some_and(|candidate| {
                                        candidate.fraction == region.fraction
                                            && candidate.contributions == region.contributions
                                    })
                            }
                            _ => false,
                        };
                        if same_owner
                            && matches!(
                                path.kind,
                                DepositionKind::SparseFill | DepositionKind::Bridge
                            )
                            && (layer.index != band.last_layer || path.physical_z_mm != physical)
                        {
                            return Err(invalid("combined sparse band duplicates fine deposition"));
                        }
                    }
                }
            }
            bands::validate_landing_alignment(self, intent, band)?;
        }
        if !matches!(intent.printer.workflow, JobWorkflow::FixedDualMarlin { .. })
            && !self.routing_tool_orders.is_empty()
        {
            return Err(invalid("single-tool plan cannot retain dual tool orders"));
        }
        if let JobWorkflow::FixedDualMarlin { job } = &intent.printer.workflow {
            if self.routing_tool_orders.len() != self.layers.len()
                || self
                    .routing_tool_orders
                    .iter()
                    .any(|order| *order != [0, 1] && *order != [1, 0])
            {
                return Err(invalid(
                    "each fixed-dual layer requires exactly both scheduled tools",
                ));
            }
            if !self.sparse_bands.is_empty() && !job.has_bound_interior() {
                return Err(invalid(
                    "routed coarse bands require an explicit same-formulation interior tool",
                ));
            }
            let mut interior_counts = [0u32; 2];
            let mut routed_segments = self
                .layers
                .len()
                .checked_mul(2)
                .ok_or_else(|| resource("fixed-dual waste count overflow"))?;
            for (layer, order) in self.layers.iter().zip(&self.routing_tool_orders) {
                let mut seen = [false; 2];
                let mut previous_rank = 0;
                for path in &layer.paths {
                    if matches!(
                        path.kind,
                        DepositionKind::Support
                            | DepositionKind::SupportInterface
                            | DepositionKind::SeparatorWall
                    ) {
                        return Err(invalid(
                            "fixed-dual model paths cannot contain supports or separators",
                        ));
                    }
                    let tool = job.tool_for_path(path)?;
                    if job.has_bound_interior()
                        && let Some(DepositionOwner::Regional { region_index }) = path.owner
                    {
                        let region = layer
                            .region_coverage
                            .process_regions
                            .get(usize::from(region_index))
                            .ok_or_else(|| invalid("routed interior region is absent"))?;
                        let owner = job.assignment_for_region(region)?;
                        if job.assignments[job.assignment_for_path(path)?].occurrence_id
                            != owner.occurrence_id
                        {
                            return Err(invalid(
                                "routed complete bead disagrees with its interior occurrence provenance",
                            ));
                        }
                    }
                    routed_segments = routed_segments
                        .checked_add(path.points_mm.len() - 1)
                        .ok_or_else(|| resource("fixed-dual model and waste count overflow"))?;
                    if routed_segments > MAX_PLAN_COUNT {
                        return Err(resource(
                            "fixed-dual model and waste share the existing segment budget",
                        ));
                    }
                    let rank = u8::from(tool != order[0]);
                    if rank < previous_rank {
                        return Err(invalid(
                            "fixed-dual model groups differ from the captured tool order",
                        ));
                    }
                    previous_rank = rank;
                    seen[usize::from(tool)] = true;
                    if matches!(path.owner, Some(DepositionOwner::Regional { .. })) {
                        interior_counts[usize::from(tool)] += (path.points_mm.len() - 1) as u32;
                    }
                }
                if seen == [false; 2] {
                    return Err(invalid(
                        "a fixed-dual layer must retain actual model deposition; both tools retain supported waste",
                    ));
                }
                if job.park_position_mm[2] <= layer.z_mm {
                    return Err(invalid(
                        "fixed-dual final park must clear every deposition layer",
                    ));
                }
            }
            if let Some(selection) = &self.interior_selection {
                let InteriorCandidateOutcome::Qualified { work } =
                    &selection.candidates[selection.selected.index()].outcome
                else {
                    return Err(invalid(
                        "selected interior construction lacks qualified ownership",
                    ));
                };
                if work.interior_segments_per_tool != interior_counts {
                    return Err(invalid(
                        "selected interior tool summary disagrees with complete regional ownership",
                    ));
                }
            }
        }
        // Every current output identity uses the reviewed Cartesian XYZ6
        // contract. A future dialect must choose its representation explicitly.
        match intent.printer.capabilities.output_dialect {
            OutputDialect::CartesianAbsoluteGcodeV1
            | OutputDialect::Marlin2SingleExtruderGcodeV1
            | OutputDialect::Marlin2FixedDualGcodeV1
            | OutputDialect::PrusaMarlinSingleExtruderGcodeV1
            | OutputDialect::KlipperSingleExtruderGcodeV1
            | OutputDialect::BambuLabGcode3mfV1 => {}
        }
        let envelope = &intent.printer.build_envelope;
        let mut lower_z = envelope.min[2];
        let mut course_lower_z = lower_z;
        let mut segments = 0usize;
        let mut object_segments = 0usize;
        let (mut skirt_paths, mut brim_paths) = (0u32, 0u32);
        let complete = matches!(intent.printer.workflow, JobWorkflow::CompleteMarlin { .. });
        let mut object_xy = [[f64::INFINITY; 2], [f64::NEG_INFINITY; 2]];
        let mut gap_start = None;
        let mut gap_from_object = false;
        let mut gap_from_interface = false;
        let alternation = hatch_alternation_keys(&self.layers);
        for (index, layer) in self.layers.iter().enumerate() {
            layer.region_coverage.validate(&intent.recipe)?;
            // The certificate and actual separator strokes are a bijection;
            // neither a missing wall nor duplicated deposition can hide in area totals.
            fn centerline_key(mut line: [[f64; 2]; 2]) -> [u64; 4] {
                line = line.map(|point| point.map(|v| if v == 0.0 { 0.0 } else { v }));
                if line[0][0]
                    .total_cmp(&line[1][0])
                    .then(line[0][1].total_cmp(&line[1][1]))
                    .is_gt()
                {
                    line.swap(0, 1);
                }
                [line[0][0], line[0][1], line[1][0], line[1][1]]
                    .map(|v| if v == 0.0 { 0 } else { v.to_bits() })
            }
            let mut separators = BTreeSet::new();
            for interface in &layer.region_coverage.process_interfaces {
                for line in &interface.centerlines_mm {
                    if !separators.insert(centerline_key(*line)) {
                        return Err(invalid("duplicate separator interface centerline"));
                    }
                }
            }
            for path in layer
                .paths
                .iter()
                .filter(|path| path.kind == DepositionKind::SeparatorWall)
            {
                for segment in path.points_mm.windows(2) {
                    let line = [
                        [segment[0][0], segment[0][1]],
                        [segment[1][0], segment[1][1]],
                    ];
                    if !separators.remove(&centerline_key(line)) {
                        return Err(invalid(
                            "separator path lacks a unique interface centerline",
                        ));
                    }
                }
            }
            if !separators.is_empty() {
                return Err(invalid(
                    "separator interface centerline has no actual deposition",
                ));
            }
            let height = layer.height_mm;
            if layer.index != index as u32
                || !layer.z_mm.is_finite()
                || !layer.section_z_mm.is_finite()
                || !height.is_finite()
                || height <= 0.0
                || height > intent.layer_height_ceiling_mm()? + self.layer_quantization_mm
                || height > intent.recipe.bead_width_mm
                || !layer.lower_z_mm.is_finite()
                || layer.lower_z_mm != lower_z
                || (layer.z_mm - layer.lower_z_mm - height).abs() > 1e-9 * height.max(1.0)
                || layer.z_mm <= lower_z
                || layer.z_mm > envelope.max[2]
                || layer.section_z_mm <= lower_z
                || layer.section_z_mm >= layer.z_mm
            {
                return Err(invalid(
                    "invalid variable-thickness layer index, deposition height or interior section height",
                ));
            }
            // Courses start at zero and advance by at most one per layer; the
            // layers sharing one course together span one admissible layer.
            let course_continues =
                index > 0 && layer.hatch_course == self.layers[index - 1].hatch_course;
            if !course_continues {
                course_lower_z = layer.lower_z_mm;
            }
            if !(index == 0 && layer.hatch_course == 0
                || index > 0
                    && (course_continues
                        || Some(layer.hatch_course)
                            == self.layers[index - 1].hatch_course.checked_add(1)))
                || layer.z_mm - course_lower_z
                    > intent.layer_height_ceiling_mm()? + self.layer_quantization_mm
            {
                return Err(invalid(
                    "hatch courses must advance by at most one and span at most one admissible layer",
                ));
            }
            lower_z = layer.z_mm;
            let fixed_axis_for = |policy, course: u32| match policy {
                RectilinearAxisPolicy::X => 1,
                RectilinearAxisPolicy::Y => 0,
                RectilinearAxisPolicy::AlternatingXY => {
                    if course.is_multiple_of(2) {
                        1
                    } else {
                        0
                    }
                }
                RectilinearAxisPolicy::AlternatingYX => {
                    if course.is_multiple_of(2) {
                        0
                    } else {
                        1
                    }
                }
            };
            // A section thinner than the minimum feature everywhere prints
            // nothing, reported as omitted.
            if layer.paths.is_empty() && layer.region_coverage.thin_omitted_area_mm2 > 0.0 {
                continue;
            }
            if layer.paths.is_empty() {
                let SupportPolicy::Breakaway { .. } = intent.recipe.supports else {
                    return Err(invalid(
                        "empty schedule layers require explicit breakaway support policy",
                    ));
                };
                if index == 0
                    || index + 1 == self.layers.len()
                    || (gap_start.is_none()
                        && !self.layers[index - 1].paths.iter().any(|p| {
                            p.kind == DepositionKind::SupportInterface || p.kind.is_model()
                        }))
                {
                    return Err(invalid(
                        "contact gap requires preceding object deposition or support interface",
                    ));
                }
                if gap_start.is_none() {
                    let preceding = &self.layers[index - 1];
                    gap_from_object = preceding.paths.iter().any(|path| path.kind.is_model());
                    gap_from_interface = preceding
                        .paths
                        .iter()
                        .any(|path| path.kind == DepositionKind::SupportInterface);
                    gap_start = Some(
                        preceding
                            .paths
                            .iter()
                            .filter(|path| {
                                path.kind.is_model()
                                    || path.kind == DepositionKind::SupportInterface
                            })
                            .try_fold(f64::NEG_INFINITY, |top, path| {
                                program_coordinates::project_xyz6_bead_height_mm(
                                    path.physical_z_mm[1],
                                    path.height_mm(),
                                )
                                .map(|interval| top.max(interval[1]))
                            })?,
                    );
                }
            } else if let Some(support_top) = gap_start {
                let eligible = |path: &&DepositionPath| {
                    (gap_from_interface && path.kind.is_model())
                        || (gap_from_object && path.kind == DepositionKind::SupportInterface)
                };
                if !layer.paths.iter().any(|path| eligible(&path)) {
                    return Err(invalid(
                        "contact gap must join object deposition and support interface",
                    ));
                }
                let SupportPolicy::Breakaway { z_gap_mm, .. } = intent.recipe.supports else {
                    return Err(invalid("contact gap requires breakaway support policy"));
                };
                let object_bottom = layer.paths.iter().filter(eligible).try_fold(
                    f64::INFINITY,
                    |bottom, path| {
                        program_coordinates::project_xyz6_bead_height_mm(
                            path.physical_z_mm[1],
                            path.height_mm(),
                        )
                        .map(|interval| bottom.min(interval[0]))
                    },
                )?;
                let min_gap = if z_gap_mm == 0.0 {
                    program_coordinates::honoured_z_gap_mm(0.0)
                } else {
                    z_gap_mm
                };
                if program_coordinates::enclosed_vertical_gap_mm(object_bottom, support_top)?
                    < min_gap
                {
                    return Err(invalid(
                        "actual XYZ6 contact gap is below the declared physical minimum",
                    ));
                }
                gap_start = None;
            }
            let has_object = layer.paths.iter().any(|p| p.kind.is_model());
            let has_support = layer.paths.iter().any(|p| {
                matches!(
                    p.kind,
                    DepositionKind::Support | DepositionKind::SupportInterface
                )
            });
            if has_object != (layer.region_coverage.section_area_mm2 > 0.0)
                || has_support != (layer.region_coverage.support_area_mm2 > 0.0)
            {
                return Err(invalid(
                    "object/support paths disagree with region ownership",
                ));
            }
            for path in &layer.paths {
                path.validate_owner()?;
                let physical = path.physical_z_mm;
                let path_height = path.height_mm();
                if path.kind.is_adhesion() {
                    let requested = match path.kind {
                        DepositionKind::Skirt => intent.recipe.skirt.is_some(),
                        _ => intent.recipe.brim.is_some(),
                    };
                    if index != 0
                        || !requested
                        || path.points_mm.len() < 4
                        || path.points_mm.first() != path.points_mm.last()
                        || !matches!(path.width, WidthProfile::Constant { .. })
                        || physical[0] != layer.lower_z_mm
                    {
                        return Err(invalid(
                            "skirt and brim are closed constant-width first-layer loops of a requested recipe policy",
                        ));
                    }
                    if path.kind == DepositionKind::Skirt {
                        skirt_paths += 1;
                    } else {
                        brim_paths += 1;
                    }
                }
                let ironing_enabled = intent.recipe.top_surface.ironing.is_some()
                    || intent
                        .recipe
                        .face_rules
                        .iter()
                        .any(|r| matches!(r.kind, FaceRuleKind::IronTop));
                if path.kind.is_ironing()
                    && (!ironing_enabled
                        || !path.arcs.is_empty()
                        || !path.overhangs.is_empty()
                        || !matches!(path.width, WidthProfile::Constant { .. })
                        || physical[0] != layer.lower_z_mm)
                {
                    return Err(invalid(
                        "ironing paths require an enabled ironing policy and constant-width planar geometry",
                    ));
                }
                if !physical.iter().all(|z| z.is_finite()) || physical[1] != layer.z_mm {
                    return Err(invalid(&format!(
                        "path physical interval exceeds owning layer: physical_z={physical:?}, height={path_height}, layer_z={}",
                        layer.z_mm
                    )));
                }
                if let Some(slot) = path.ams_slot {
                    let ams = match &intent.printer.workflow {
                        JobWorkflow::CompleteMarlin { job } => job.bambu_ams(),
                        _ => None,
                    };
                    let Some(ams) = ams else {
                        return Err(invalid(
                            "path ams_slot override requires an enabled Bambu AMS configuration",
                        ));
                    };
                    if !path.kind.is_model() || usize::from(slot) >= ams.slots.len() {
                        return Err(invalid(
                            "path ams_slot must target a model path within declared AMS slot bounds",
                        ));
                    }
                }
                let process = intent.process_for_path(path)?;
                let first_speed = if layer.index == 0 {
                    process.policy.first_layer_speed_factor
                } else {
                    1.0
                };
                let first_flow = if layer.index == 0 {
                    process.policy.first_layer_flow_factor
                } else {
                    1.0
                };
                let (bridge_speed, bridge_flow) = if path.kind == DepositionKind::Bridge {
                    (
                        process.policy.bridge_speed_factor,
                        process.policy.bridge_flow_factor,
                    )
                } else {
                    (1.0, 1.0)
                };
                let speed = process.speed_mm_s * first_speed * bridge_speed;
                let feed = (speed * 60_000_000.0).round() / 1_000_000.0;
                let edges = path.checked_edges()?;
                // Ownership binds the complete path, not the current edge.
                // Resolve once; each actual edge still checks its own width
                // against that tool and the complete captured process envelope.
                let owning_tool = match &intent.printer.workflow {
                    JobWorkflow::FixedDualMarlin { job } => {
                        Some(&job.tools[usize::from(job.tool_for_path(path)?)])
                    }
                    _ => None,
                };
                for edge in edges {
                    let width = edge.width_mm;
                    let tool_admits =
                        owning_tool.is_none_or(|tool| tool.admits_deposition(width, path_height));
                    if !intent.admits_deposition(width, path_height) || !tool_admits {
                        return Err(invalid(&format!(
                            "path dimensions exceed local deposition limits or owning layer: width={width}, physical_z={physical:?}, height={path_height}, layer_z={}, limits={:?}",
                            layer.z_mm, intent.printer.deposition_limits
                        )));
                    }
                    let area = ((width - path_height) * path_height
                        + std::f64::consts::PI * (path_height * 0.5).powi(2))
                        * process.flow_multiplier
                        * first_flow
                        * bridge_flow;
                    // A single-tool edge slows to the flow ceiling ([`speeds`]);
                    // a routed job's admitted speed must already fit it.
                    if !area.is_finite()
                        || area <= 0.0
                        || !feed.is_finite()
                        || feed < 0.000001
                        || (owning_tool.is_some()
                            && area * feed / 60.0 > process.max_volumetric_flow_mm3_s)
                    {
                        return Err(invalid(
                            "path dimensions exceed emitted-feed volumetric flow limit",
                        ));
                    }
                }
                let ordinary_lower = layer.lower_z_mm;
                if physical[0] != ordinary_lower
                    && (!(path.kind == DepositionKind::SparseFill
                        || path.kind == DepositionKind::Bridge
                            && matches!(path.owner, Some(DepositionOwner::Regional { .. })))
                        || !self.sparse_bands.iter().any(|band| {
                            band.last_layer == layer.index
                                && band.owner == path.owner
                                && band.disposition == SparseBandDisposition::Combined
                                && self
                                    .layers
                                    .get(band.first_layer as usize)
                                    .is_some_and(|first| physical[0] == first.lower_z_mm)
                        }))
                {
                    return Err(invalid(
                        "coarse interval requires schedule-contiguous combined regional sparse ownership",
                    ));
                }
                if let Some(DepositionOwner::Regional { region_index }) = path.owner {
                    if usize::from(region_index) >= layer.region_coverage.process_regions.len() {
                        return Err(invalid(
                            "deposition regional owner index is outside its layer coverage",
                        ));
                    }
                    if path.road_ranges().any(|(first, last)| last != first + 1)
                        && !(path.kind == DepositionKind::SparseFill
                            && matches!(
                                intent.recipe.sparse_infill,
                                SparseInfillPolicy::Gyroid | SparseInfillPolicy::WebRoof { .. }
                            ))
                    {
                        return Err(invalid(
                            "regional deposition requires ordinary rows, Gyroid curves or Cathedral cell loops",
                        ));
                    }
                }
                if let Some(DepositionOwner::RegionalSkinBridge {
                    region_index, skin, ..
                }) = path.owner
                    && !layer
                        .region_coverage
                        .skin_bridge_domains
                        .iter()
                        .any(|domain| domain.region_index == region_index && domain.skin == skin)
                {
                    return Err(invalid(
                        "mixed skin bridge is missing its source-classified domains",
                    ));
                }
                if matches!(
                    path.kind,
                    DepositionKind::Support | DepositionKind::SupportInterface
                ) && matches!(intent.recipe.supports, SupportPolicy::Disabled)
                {
                    return Err(invalid(
                        "support deposition requires enabled support policy",
                    ));
                }
                if path.points_mm.len() < 2 {
                    return Err(invalid("deposition path requires at least two points"));
                }
                segments = segments
                    .checked_add(path.points_mm.len() - 1)
                    .ok_or_else(|| resource("segment count overflow"))?;
                if path.kind.is_model() {
                    object_segments += path.points_mm.len() - 1;
                }
                if segments > MAX_PLAN_COUNT {
                    return Err(resource("deposition segment limit exceeded"));
                }
                // Automatic walls include open thin-feature and junction arms.
                // Only immutable Wall ownership admits that construction purpose;
                // unowned/other-role perimeters must not borrow this exception.
                if path.kind == DepositionKind::Perimeter
                    && path.owner != Some(DepositionOwner::Wall)
                    && path.points_mm.first() != path.points_mm.last()
                {
                    return Err(invalid(
                        "perimeter closure must be explicit unless owned by Wall",
                    ));
                }
                let mut fixed_axis = matches!(
                    path.kind,
                    DepositionKind::BottomSkin
                        | DepositionKind::TopSkin
                        | DepositionKind::SolidFill
                        | DepositionKind::SparseFill
                )
                .then(|| {
                    // A landing-aligned coarse band follows the course of the
                    // ordinary layer it lands beneath.
                    let own = alternation[index];
                    let course = if path.physical_z_mm[0] == layer.lower_z_mm {
                        own
                    } else {
                        self.sparse_bands
                            .iter()
                            .find(|band| {
                                band.landing_aligned
                                    && band.last_layer == layer.index
                                    && band.owner == path.owner
                            })
                            .map_or(own, |band| {
                                let landing = band.last_layer as usize + 1;
                                if landing < self.layers.len() {
                                    alternation[landing]
                                } else {
                                    own.saturating_add(1)
                                }
                            })
                    };
                    fixed_axis_for(
                        if path.kind == DepositionKind::TopSkin {
                            intent.recipe.top_skin_axis
                        } else {
                            intent.recipe.rectilinear_axis
                        },
                        course,
                    )
                });
                if path.kind == DepositionKind::SparseFill
                    && matches!(intent.recipe.sparse_infill, SparseInfillPolicy::Grid)
                {
                    if path.physical_z_mm != [layer.lower_z_mm, layer.z_mm] {
                        return Err(invalid(
                            "two-axis sparse paths require a fine physical interval",
                        ));
                    }
                    // Each road between wall connectors is one straight row
                    // along build X or Y; connectors may turn between families.
                    for (first, last) in path.road_ranges() {
                        if last != first + 1 {
                            return Err(invalid(
                                "two-axis sparse roads must each be one straight row",
                            ));
                        }
                        let a = program_coordinates::project_xyz6_point_mm(path.points_mm[first])?;
                        let b = program_coordinates::project_xyz6_point_mm(path.points_mm[last])?;
                        if (a[0] == b[0]) == (a[1] == b[1]) {
                            return Err(invalid("two-axis sparse row must follow build X or Y"));
                        }
                    }
                    fixed_axis = None;
                }
                if path.kind == DepositionKind::SparseFill
                    && matches!(
                        intent.recipe.sparse_infill,
                        SparseInfillPolicy::Gyroid
                            | SparseInfillPolicy::CrossHatch
                            | SparseInfillPolicy::Lightning
                            | SparseInfillPolicy::WebRoof { .. }
                    )
                {
                    if path.physical_z_mm != [layer.lower_z_mm, layer.z_mm] {
                        return Err(invalid(
                            "Gyroid, CrossHatch, Lightning and Cathedral paths require fine physical intervals",
                        ));
                    }
                    fixed_axis = None;
                }
                let mut previous_fixed_coordinate = None;
                for (point_index, point) in path.points_mm.iter().enumerate() {
                    if (0..3).any(|i| {
                        !point[i].is_finite()
                            || point[i] < envelope.min[i]
                            || point[i] > envelope.max[i]
                    }) || point[2] != layer.z_mm
                    {
                        return Err(invalid(
                            "path point is nonfinite, out of envelope or not planar",
                        ));
                    }
                    if let Some(axis) = fixed_axis {
                        // Bind ordinary deposition to actual emitted XYZ6
                        // coordinates, not a geometric angular tolerance.
                        let coordinate =
                            program_coordinates::project_xyz6_coordinate_mm(point[axis])?;
                        // A connector moves to the next road: the axis rule
                        // applies within each road.
                        if previous_fixed_coordinate.is_some_and(|previous| previous != coordinate)
                            && !(point_index > 0 && path.is_connector_edge(point_index - 1))
                        {
                            return Err(invalid(
                                "ordinary deposition segment violates the authored rectilinear axis",
                            ));
                        }
                        previous_fixed_coordinate = Some(coordinate);
                    }
                    if complete {
                        for axis in 0..2 {
                            object_xy[0][axis] = object_xy[0][axis].min(point[axis]);
                            object_xy[1][axis] = object_xy[1][axis].max(point[axis]);
                        }
                    }
                }
                if path.points_mm.windows(2).any(|w| {
                    w[0] == w[1] || !(w[1][0] - w[0][0]).hypot(w[1][1] - w[0][1]).is_finite()
                }) {
                    return Err(invalid(
                        "deposition segments must have finite positive length",
                    ));
                }
            }
        }
        if let JobWorkflow::CompleteMarlin { job } = &intent.printer.workflow {
            // The park lifts above the highest emitted Z, within the envelope.
            if self
                .layers
                .iter()
                .any(|layer| layer.z_mm >= intent.printer.build_envelope.max[2])
            {
                return Err(invalid(
                    "final park needs clearance above every deposition layer within the envelope",
                ));
            }
            let [object_min, object_max] = &mut object_xy;
            for (axis, (minimum, maximum)) in
                object_min.iter_mut().zip(object_max.iter_mut()).enumerate()
            {
                let scale = minimum
                    .abs()
                    .max(maximum.abs())
                    .max(job.prime_start_mm[axis].abs())
                    .max(job.prime_end_mm[axis].abs())
                    .max(1.0);
                // Two independent XYZ6 half-steps (object and prime), plus
                // the replay's scale-aware arithmetic allowance for each.
                let padding = intent.recipe.bead_width_mm * 0.5
                    + program_coordinates::XYZ6_QUANTUM_MM
                    + 64.0 * f64::EPSILON * scale;
                *minimum -= padding;
                *maximum += padding;
                if !minimum.is_finite() || !maximum.is_finite() {
                    return Err(invalid("prime exclusion envelope exceeds numeric range"));
                }
            }
            let rounded_start = program_coordinates::project_xyz6_point_mm(job.prime_start_mm)?;
            let rounded_end = program_coordinates::project_xyz6_point_mm(job.prime_end_mm)?;
            if rounded_start
                .iter()
                .chain(&rounded_end)
                .any(|value| !value.is_finite())
                || prime_intersects_bounds(rounded_start, rounded_end, object_xy)
            {
                return Err(invalid(
                    "rounded priming violates conservative XY ownership exclusion",
                ));
            }
            if prime_intersects_bounds(job.prime_start_mm, job.prime_end_mm, object_xy) {
                return Err(invalid(
                    "priming intersects conservative object XY ownership envelope",
                ));
            }
        }
        if segments == 0 || object_segments == 0 {
            return Err(invalid("print plan has no object deposition"));
        }
        let adhesion = &self.adhesion;
        if adhesion.skirt_paths != skirt_paths
            || adhesion.brim_paths != brim_paths
            || (adhesion.brim_islands == 0) != (brim_paths == 0)
            || (intent.recipe.skirt.is_none()
                && (adhesion.skirt_paths | adhesion.skirt_loops_outside_envelope) != 0)
            || (intent.recipe.brim.is_none()
                && (adhesion.brim_islands
                    | adhesion.brim_paths
                    | adhesion.brim_loops_outside_envelope)
                    != 0)
        {
            return Err(invalid(
                "adhesion summary disagrees with the first layer's skirt and brim paths",
            ));
        }
        Ok(ReplayPlanFacts {
            prime_exclusion: complete.then_some(object_xy),
            alternation,
            execution,
        })
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ManufacturingProvenance {
    pub project_id: ProjectId,
    pub input_revision: ProjectRevision,
    pub input_hash: SourceHash,
    #[serde(deserialize_with = "definitions")]
    pub definitions: Vec<StoredDefinition>,
    #[serde(deserialize_with = "occurrences")]
    pub occurrences: Vec<OccurrenceRecord>,
    pub intent: ManufacturingIntent,
    pub surface_overlays: SurfaceOverlays,
    pub process_document: ProcessDocument,
    #[serde(deserialize_with = "bounded_image_contents")]
    pub surface_images: Vec<SurfaceImageContent>,
    pub kernel: KernelIdentity,
    pub planner_version: String,
    pub emitter_version: String,
    pub verifier_version: String,
}
impl ManufacturingProvenance {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        if matches!(
            self.intent.recipe.sparse_infill,
            SparseInfillPolicy::Grid
                | SparseInfillPolicy::Gyroid
                | SparseInfillPolicy::WebRoof { .. }
        ) && (self
            .process_document
            .layers
            .iter()
            .any(|layer| layer.enabled && !layer.operations.is_empty())
            || self
                .surface_overlays
                .layers
                .iter()
                .any(|layer| layer.enabled))
        {
            return Err(invalid(
                "structured infill currently excludes enabled process and finish layers",
            ));
        }
        if self.surface_images.capacity() > crate::surface::MAX_SURFACE_IMAGES {
            return Err(resource(
                "surface image content table allocation budget exceeded",
            ));
        }
        if self
            .surface_images
            .iter()
            .map(|image| image.image_hash.allocated_bytes())
            .sum::<usize>()
            > crate::surface::MAX_SURFACE_DOCUMENT_BYTES
        {
            return Err(resource(
                "surface image content identity allocation budget exceeded",
            ));
        }
        validate_image_contents(&self.surface_overlays.images, &self.surface_images)
            .map_err(|e| invalid(&e.message))?;
        label(&self.kernel.name)?;
        label(&self.kernel.version)?;
        label(&self.kernel.revision)?;
        label(&self.planner_version)?;
        label(&self.emitter_version)?;
        label(&self.verifier_version)?;
        if self.definitions.is_empty() || self.occurrences.is_empty() {
            return Err(ManufacturingError::new(
                ManufacturingErrorCode::EmptyProject,
                "manufacturing provenance requires geometry",
            ));
        }
        let hash = input_fingerprint(
            &self.project_id,
            &self.definitions,
            &self.occurrences,
            &self.intent,
            &self.surface_overlays,
            &self.process_document,
        )?;
        if hash != self.input_hash {
            return Err(ManufacturingError::new(
                ManufacturingErrorCode::CorruptArtifact,
                "provenance input hash mismatch",
            ));
        }
        Ok(())
    }
}
fn required_option<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    Option::<T>::deserialize(deserializer)
}

fn validate_routing_totals(
    routing: Option<&FixedDualVerification>,
    model_segments: u32,
    model_volume: f64,
    model_filament: f64,
    support_segments: u32,
) -> Result<u32, ManufacturingError> {
    let Some(routing) = routing else {
        return Ok(0);
    };
    routing.validate()?;
    if support_segments != 0
        || model_segments < routing.tools[0].waste_deposition_segments
        || routing.selection_count < routing.tools[0].waste_deposition_segments + 1
        || routing.selection_count > routing.tools[0].waste_deposition_segments * 2 + 1
        || routing.tools.iter().any(|tool| {
            tool.waste_deposition_segments != routing.tools[0].waste_deposition_segments
        })
        || routing
            .tools
            .iter()
            .map(|tool| tool.model_deposition_segments)
            .sum::<u32>()
            != model_segments
        || routing
            .tools
            .iter()
            .map(|tool| tool.model_volume_mm3)
            .sum::<f64>()
            != model_volume
        || routing
            .tools
            .iter()
            .map(|tool| tool.model_filament_length_mm)
            .sum::<f64>()
            != model_filament
    {
        return Err(invalid(
            "routed model accounting disagrees with report totals",
        ));
    }
    Ok(routing
        .tools
        .iter()
        .map(|tool| tool.waste_deposition_segments)
        .sum())
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct VerificationReport {
    #[serde(deserialize_with = "required_option")]
    pub job_time: Option<JobTimeLedger>,
    pub layer_height: LayerHeightAssessment,
    pub verified: bool,
    #[serde(deserialize_with = "descriptions")]
    pub coverage: Vec<String>,
    #[serde(deserialize_with = "descriptions")]
    pub limitations: Vec<String>,
    pub deposition_segments: u32,
    pub travel_segments: u32,
    pub deposited_volume_mm3: f64,
    pub filament_length_mm: f64,
    pub max_position_error_mm: f64,
    pub max_extrusion_error_mm: f64,
    pub lifecycle_motion_count: u32,
    pub priming_filament_length_mm: f64,
    pub support_deposition_segments: u32,
    pub support_deposited_volume_mm3: f64,
    pub support_filament_length_mm: f64,
    /// Skirt and brim: intentional non-model first-layer deposition.
    pub adhesion_deposition_segments: u32,
    pub adhesion_filament_length_mm: f64,
    pub retraction_count: u32,
    pub retracted_filament_mm: f64,
    #[serde(deserialize_with = "required_option")]
    pub routing: Option<FixedDualVerification>,
    /// Object/support deposition segments whose feed the volumetric flow
    /// ceiling lowered below their role speed.
    pub flow_limited_segments: u32,
    /// Layers slowed to meet the minimum layer time, and the smallest uniform
    /// speed scale among them (1 when none).
    pub cooling_slowed_layers: u32,
    pub minimum_cooling_scale: f64,
    /// Print time estimated from the decoded commands under the job's
    /// declared print-time model; null without one. Not a measurement.
    #[serde(deserialize_with = "required_option")]
    pub estimated_seconds: Option<f64>,
    /// Independently decoded single-nozzle Bambu AMS accounting, when AMS is active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub ams: Option<AmsVerification>,
}
impl VerificationReport {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        if !(self.minimum_cooling_scale > 0.0 && self.minimum_cooling_scale <= 1.0)
            || (self.cooling_slowed_layers == 0) != (self.minimum_cooling_scale == 1.0)
            || self
                .estimated_seconds
                .is_some_and(|t| !t.is_finite() || t < 0.0)
        {
            return Err(invalid(
                "verification speed report or print-time estimate is inconsistent",
            ));
        }
        if let Some(time) = &self.job_time {
            time.validate()?;
            let route = self
                .routing
                .as_ref()
                .ok_or_else(|| invalid("job time requires complete routed commands"))?;
            if time.model_moves != self.deposition_segments
                || Some(time.auxiliary_moves)
                    != route.tools[0]
                        .waste_deposition_segments
                        .checked_add(route.tools[1].waste_deposition_segments)
                || Some(time.travel_moves)
                    != self
                        .travel_segments
                        .checked_add(self.lifecycle_motion_count)
                || Some(time.feeder_moves)
                    != self
                        .retraction_count
                        .checked_mul(2)
                        .and_then(|n| n.checked_sub(2))
                || time.selections_per_tool.iter().sum::<u32>() != route.selection_count
                || time.selections_per_tool
                    != [route.selection_count.div_ceil(2), route.selection_count / 2]
            {
                return Err(invalid(
                    "job time ledger does not cover the complete verified command inventory",
                ));
            }
        }
        self.layer_height.validate()?;
        if let Some(ams) = &self.ams {
            if self.routing.is_some() {
                return Err(invalid(
                    "single-nozzle AMS and fixed-dual routing are mutually exclusive",
                ));
            }
            ams.validate()?;
        }
        let waste_segments = validate_routing_totals(
            self.routing.as_ref(),
            self.deposition_segments,
            self.deposited_volume_mm3,
            self.filament_length_mm,
            self.support_deposition_segments,
        )?;
        if self
            .deposition_segments
            .checked_add(self.support_deposition_segments)
            .and_then(|n| n.checked_add(waste_segments))
            .and_then(|n| n.checked_add(self.adhesion_deposition_segments))
            .is_none()
        {
            return Err(resource("verification segment limit exceeded"));
        }
        if !self.adhesion_filament_length_mm.is_finite()
            || self.adhesion_filament_length_mm < 0.0
            || (self.adhesion_deposition_segments == 0) != (self.adhesion_filament_length_mm == 0.0)
        {
            return Err(invalid(
                "verification skirt/brim count disagrees with its filament",
            ));
        }
        if let Some(routing) = &self.routing
            && (self.retraction_count != routing.selection_count
                || routing
                    .tools
                    .iter()
                    .any(|tool| tool.outstanding_retraction_mm <= 0.0))
        {
            return Err(invalid(
                "fixed-dual final pressure debt or retraction count mismatch",
            ));
        }
        if (self.routing.is_some()
            && (self.lifecycle_motion_count != 2
                || self.priming_filament_length_mm
                    != self
                        .routing
                        .as_ref()
                        .unwrap()
                        .tools
                        .iter()
                        .map(|tool| tool.waste_filament_length_mm)
                        .sum::<f64>()))
            || (self.routing.is_none()
                && self.lifecycle_motion_count != 0
                && self.lifecycle_motion_count != 4)
            || (self.lifecycle_motion_count == 0 && self.priming_filament_length_mm != 0.0)
            || (self.lifecycle_motion_count == 4 && self.priming_filament_length_mm <= 0.0)
        {
            return Err(invalid("invalid lifecycle motion count"));
        }
        if [
            self.deposited_volume_mm3,
            self.filament_length_mm,
            self.max_position_error_mm,
            self.max_extrusion_error_mm,
            self.priming_filament_length_mm,
            self.support_deposited_volume_mm3,
            self.support_filament_length_mm,
            self.retracted_filament_mm,
        ]
        .iter()
        .any(|v| !v.is_finite() || *v < 0.0)
        {
            return Err(invalid(
                "verification measurements must be finite and nonnegative",
            ));
        }
        if (self.retraction_count == 0) != (self.retracted_filament_mm == 0.0)
            || (self.support_deposition_segments == 0) != (self.support_filament_length_mm == 0.0)
            || (self.support_deposition_segments == 0) != (self.support_deposited_volume_mm3 == 0.0)
        {
            return Err(invalid(
                "verification process/support counts disagree with measurements",
            ));
        }
        if self.coverage.len() > 64 || self.limitations.len() > 64 {
            return Err(resource("verification description limit exceeded"));
        }
        for value in self.coverage.iter().chain(&self.limitations) {
            label(value)?;
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ManufacturingSummary {
    pub layer_height: LayerHeightAssessment,
    pub layers: u32,
    pub paths: u32,
    pub deposition_segments: u32,
    pub deposited_volume_mm3: f64,
    pub filament_length_mm: f64,
    pub support_deposition_segments: u32,
    pub support_deposited_volume_mm3: f64,
    pub support_filament_length_mm: f64,
    pub adhesion_deposition_segments: u32,
    pub adhesion_filament_length_mm: f64,
    pub software_only: bool,
    pub surface_resolution: SurfaceResolutionTotals,
    pub native_geometry: NativeGeometryCoverageSummary,
    #[serde(deserialize_with = "process_resolution")]
    pub process_resolution: Vec<ProcessRegionResolution>,
    #[serde(deserialize_with = "required_option")]
    pub routing: Option<FixedDualVerification>,
}
impl ManufacturingSummary {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        self.layer_height.validate()?;
        if self.layer_height.layer_count != self.layers {
            return Err(invalid(
                "layer-height assessment count disagrees with summary",
            ));
        }
        let waste_segments = validate_routing_totals(
            self.routing.as_ref(),
            self.deposition_segments,
            self.deposited_volume_mm3,
            self.filament_length_mm,
            self.support_deposition_segments,
        )?;
        if let Some(routing) = &self.routing
            && (routing.selection_count < self.layers + 1
                || routing.selection_count > self.layers.saturating_mul(2).saturating_add(1)
                || routing.tools.iter().any(|tool| {
                    tool.waste_deposition_segments != self.layers
                        || tool.outstanding_retraction_mm <= 0.0
                }))
        {
            return Err(invalid(
                "fixed-dual summary layers disagree with route accounting",
            ));
        }
        self.surface_resolution.validate()?;
        self.native_geometry.validate()?;
        validate_process_resolution(&self.process_resolution)?;
        if self.process_resolution.capacity() > MAX_PROCESS_REGIONS {
            return Err(resource("process resolution allocation limit exceeded"));
        }
        if self.native_geometry.certified_layer_count != self.layers {
            return Err(invalid(
                "native geometry coverage does not bind summary layers",
            ));
        }
        let deposited = self
            .deposition_segments
            .checked_add(self.support_deposition_segments)
            .and_then(|n| n.checked_add(self.adhesion_deposition_segments));
        if self.layers == 0
            || self.paths == 0
            || deposited.is_none_or(|n| self.paths > n)
            || deposited
                .and_then(|n| n.checked_add(waste_segments))
                .is_none()
            || !self.adhesion_filament_length_mm.is_finite()
            || self.adhesion_filament_length_mm < 0.0
            || (self.adhesion_deposition_segments == 0) != (self.adhesion_filament_length_mm == 0.0)
        {
            return Err(invalid("invalid manufacturing summary counts"));
        }
        positive(&[self.deposited_volume_mm3, self.filament_length_mm])?;
        if [
            self.support_deposited_volume_mm3,
            self.support_filament_length_mm,
        ]
        .iter()
        .any(|v| !v.is_finite() || *v < 0.0)
        {
            return Err(invalid(
                "support summary measurements must be finite and nonnegative",
            ));
        }
        if !self.software_only {
            return Err(invalid("manufacturing artifacts must be software-only"));
        }
        Ok(())
    }
}
/// Media type of the raw emitted program artifact carried beside its bundle.
pub const MANUFACTURING_PROGRAM_MEDIA_TYPE: &str = "application/x-spiling-manufacturing-program";
/// Identity of the exact emitted program bytes. The bytes are a separate
/// immutable artifact; this descriptor binds a bundle and its record to them.
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProgramDescriptor {
    pub hash: SourceHash,
    /// Exact raw length; bounded far below 2^53, so JSON numbers stay exact.
    #[ts(type = "number")]
    pub byte_count: u64,
}
impl ProgramDescriptor {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        if self.byte_count == 0 || self.byte_count > u64::from(MAX_MANUFACTURING_PROGRAM_BYTES) {
            return Err(resource("manufacturing program size is invalid"));
        }
        Ok(())
    }
    /// Check exact raw bytes against this descriptor.
    pub fn matches(&self, byte_count: u64, digest: &[u8; 32]) -> bool {
        self.byte_count == byte_count && self.hash == SourceHash::from_digest(digest)
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ManufacturingBundle {
    pub schema_version: u32,
    pub provenance: ManufacturingProvenance,
    pub plan: NormalizedPrintPlan,
    /// The program bytes travel separately; consumers pair them by this identity.
    pub program: ProgramDescriptor,
    pub verification: VerificationReport,
}
fn bundle_segment_count(path: &DepositionPath) -> Result<usize, ManufacturingError> {
    if path.points_mm.len() < 2 {
        return Err(invalid("bundle path has fewer than two points"));
    }
    Ok(path.points_mm.len() - 1)
}

impl ManufacturingBundle {
    /// Validate the envelope and its provenance bindings. Plan semantics
    /// are checked at construction and again by independent program replay.
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        if self.schema_version != MANUFACTURING_SCHEMA_VERSION {
            return Err(invalid("unsupported manufacturing bundle schema"));
        }
        self.provenance.validate()?;
        let expected_native_analyses =
            if self.plan.native_geometry.evidence == PreflightEvidence::Certified {
                self.provenance.occurrences.len()
            } else {
                0
            };
        if self.plan.native_geometry.height_analysis_count as usize != expected_native_analyses {
            return Err(invalid(
                "native geometry coverage does not bind captured occurrences",
            ));
        }
        let recipe = &self.provenance.intent.recipe;
        let process = &self.provenance.process_document;
        let scope_matches = |scope: &crate::surface::SurfaceScope,
                             definition_id: &DefinitionId,
                             occurrence_id: OccurrenceId| {
            match scope {
                crate::surface::SurfaceScope::Definition { definition_id: id } => {
                    id == definition_id
                }
                crate::surface::SurfaceScope::Occurrence {
                    occurrence_id: id,
                    expected_definition_id,
                } => *id == occurrence_id && expected_definition_id == definition_id,
            }
        };
        for record in &self.plan.process_resolution {
            let source_known = self.provenance.occurrences.iter().any(|occurrence| {
                occurrence.occurrence_id == record.occurrence_id
                    && occurrence.definition_id == record.definition_id
            });
            let operation_known = process.layers.iter().any(|layer| {
                layer.enabled
                    && layer.layer_id == record.provenance.layer_id
                    && scope_matches(&layer.scope, &record.definition_id, record.occurrence_id)
                    && layer.operations.iter().any(|operation| {
                        operation.operation_id == record.provenance.operation_id
                            && matches!(
                                operation.selector,
                                crate::process::ProcessSelector::SourceBoxMm { .. }
                            )
                            && matches!(
                                operation.action,
                                crate::process::ProcessAction::Replace { .. }
                            )
                    })
            });
            if !source_known || !operation_known {
                return Err(invalid(
                    "process resolution references unknown source or box operation",
                ));
            }
        }
        let has_overrides = self.provenance.occurrences.iter().any(|occurrence| {
            process
                .resolve(
                    &occurrence.definition_id,
                    occurrence.occurrence_id,
                    recipe.infill_fraction,
                )
                .provenance
                .is_some()
                || process.layers.iter().any(|layer| {
                    layer.enabled
                        && scope_matches(
                            &layer.scope,
                            &occurrence.definition_id,
                            occurrence.occurrence_id,
                        )
                        && layer.operations.iter().any(|operation| {
                            matches!(
                                operation.selector,
                                crate::process::ProcessSelector::SourceBoxMm { .. }
                            )
                        })
                })
        });
        for (layer, index, region) in self.plan.layers.iter().flat_map(|layer| {
            layer
                .region_coverage
                .process_regions
                .iter()
                .enumerate()
                .map(move |(index, region)| (layer, index, region))
        }) {
            if region.contributions.is_empty() && has_overrides {
                return Err(invalid(
                    "process region omits captured override attribution",
                ));
            }
            for contribution in &region.contributions {
                if !self.provenance.occurrences.iter().any(|occurrence| {
                    occurrence.occurrence_id == contribution.occurrence_id
                        && occurrence.definition_id == contribution.definition_id
                }) {
                    return Err(invalid(
                        "process region references an unknown or inconsistent occurrence",
                    ));
                }
                if let Some(plate) = layer
                    .region_coverage
                    .process_diaphragms
                    .iter()
                    .find(|plate| usize::from(plate.region_index) == index)
                {
                    let occurrence = self
                        .provenance
                        .occurrences
                        .iter()
                        .find(|occurrence| {
                            occurrence.occurrence_id == plate.occurrence_id
                                && occurrence.definition_id == plate.definition_id
                        })
                        .ok_or_else(|| {
                            invalid("permanent diaphragm references an unknown occurrence")
                        })?;
                    diaphragm::validate_binding(
                        plate,
                        process,
                        &occurrence.pose,
                        recipe.infill_fraction,
                    )?;
                    continue;
                }
                let resolved = process.resolve(
                    &contribution.definition_id,
                    contribution.occurrence_id,
                    recipe.infill_fraction,
                );
                let spatial = process.layers.iter().any(|layer| {
                    layer.enabled
                        && scope_matches(
                            &layer.scope,
                            &contribution.definition_id,
                            contribution.occurrence_id,
                        )
                        && layer.operations.iter().any(|operation| {
                            matches!(
                                operation.selector,
                                crate::process::ProcessSelector::SourceBoxMm { .. }
                            )
                        })
                });
                // Without spatial geometry, validate captured operation/source/value
                // binding, not an invented whole-volume winner for a box partition.
                let required_functional_solid = region.material_domain.is_some_and(|reference| {
                    reference.role == MaterialConstructionRole::FunctionalRegion
                        || (reference.role == MaterialConstructionRole::FunctionalBase
                            && region.functional_solid_zone.is_some())
                });
                let valid = if spatial {
                    match contribution.provenance {
                        None => {
                            region.fraction
                                == if required_functional_solid {
                                    1.0
                                } else {
                                    recipe.infill_fraction
                                }
                        }
                        Some(provenance) => process.layers.iter().any(|layer| {
                            layer.enabled
                                && layer.layer_id == provenance.layer_id
                                && scope_matches(
                                    &layer.scope,
                                    &contribution.definition_id,
                                    contribution.occurrence_id,
                                )
                                && layer.operations.iter().any(|operation| {
                                    operation.operation_id == provenance.operation_id
                                        && operation.action
                                            == crate::process::ProcessAction::Replace {
                                                value:
                                                    crate::process::ProcessValue::SparseFraction {
                                                        fraction: region.fraction,
                                                    },
                                            }
                                        && (!matches!(
                                            operation.selector,
                                            crate::process::ProcessSelector::SourceBoxMm { .. }
                                        ) || self.plan.process_resolution.iter().any(
                                            |record| {
                                                record.occurrence_id == contribution.occurrence_id
                                                    && record.definition_id
                                                        == contribution.definition_id
                                                    && record.provenance == provenance
                                                    && record.status == ProcessRegionStatus::Applied
                                            },
                                        ))
                                })
                        }),
                    }
                } else {
                    resolved.provenance == contribution.provenance
                        && (resolved.fraction == region.fraction
                            || (required_functional_solid
                                && contribution.provenance.is_none()
                                && region.fraction == 1.0))
                };
                if !valid {
                    return Err(invalid(
                        "process region disagrees with captured process attribution",
                    ));
                }
            }
        }
        for interface in self
            .plan
            .layers
            .iter()
            .flat_map(|layer| &layer.region_coverage.process_interfaces)
        {
            let occurrence_known = self.provenance.occurrences.iter().any(|occurrence| {
                occurrence.occurrence_id == interface.occurrence_id
                    && occurrence.definition_id == interface.definition_id
            });
            let authorized = process.layers.iter().any(|layer| {
                layer.enabled
                    && layer.layer_id == interface.provenance.layer_id
                    && scope_matches(
                        &layer.scope,
                        &interface.definition_id,
                        interface.occurrence_id,
                    )
                    && layer.operations.iter().any(|operation| {
                        operation.operation_id == interface.provenance.operation_id
                            && matches!(
                                operation.selector,
                                crate::process::ProcessSelector::SourceBoxMm { .. }
                            )
                            && matches!(
                                operation.action,
                                crate::process::ProcessAction::Replace { .. }
                            )
                            && operation.interface
                                == Some(crate::process::ProcessInterfacePermission::SeparatorWall)
                    })
            });
            if !occurrence_known || !authorized || interface.thickness_mm != recipe.bead_width_mm {
                return Err(invalid(
                    "separator interface lacks captured source permission or bead width",
                ));
            }
        }
        resolution::validate_attribution(
            &self.plan.surface_resolution,
            &self.provenance.surface_overlays,
            &self.provenance.occurrences,
        )?;
        self.verification.validate()?;
        self.verification
            .validate_time_model(&self.provenance.intent.printer.workflow)?;
        if let Some(selection) = &self.plan.interior_selection {
            selection.validate_current(&self.program.hash, &self.verification)?;
        }

        let execution = self.plan.execution_intent(&self.provenance.intent)?;
        match (&execution.printer.workflow, &self.verification.routing) {
            (JobWorkflow::DiagnosticBodyOnly, None)
                if self.verification.lifecycle_motion_count == 0 => {}
            (JobWorkflow::CompleteMarlin { .. }, None)
                if self.verification.lifecycle_motion_count == 4 => {}
            (JobWorkflow::FixedDualMarlin { job }, Some(routing)) => {
                if self.provenance.occurrences.len() != job.assignments.len()
                    || self
                        .provenance
                        .surface_overlays
                        .layers
                        .iter()
                        .any(|layer| layer.enabled)
                    || self
                        .provenance
                        .process_document
                        .layers
                        .iter()
                        .any(|layer| layer.enabled && !layer.operations.is_empty())
                    || routing.selection_count != self.plan.routing_selection_count()
                {
                    return Err(invalid(
                        "fixed-dual captured source, finish, process or selection attribution mismatch",
                    ));
                }
                for assignment in &job.assignments {
                    if !self
                        .provenance
                        .occurrences
                        .iter()
                        .any(|occurrence| occurrence.occurrence_id == assignment.occurrence_id)
                    {
                        return Err(invalid(
                            "fixed-dual assignment does not bind a captured source occurrence",
                        ));
                    }
                }
                for construction in &job.surface_constructions {
                    let occurrence = self
                        .provenance
                        .occurrences
                        .iter()
                        .find(|o| {
                            o.occurrence_id == construction.occurrence_id
                                && o.definition_id == construction.definition_id
                        })
                        .ok_or_else(|| {
                            invalid("surface construction has no captured source occurrence")
                        })?;
                    if !self.provenance.definitions.iter().any(|d| {
                        d.definition_id == occurrence.definition_id
                            && d.provenance.source_hash == construction.source_hash
                    }) {
                        return Err(invalid(
                            "surface construction immutable source binding mismatch",
                        ));
                    }
                }
                if let Some(construction) = &job.functional_construction {
                    let occurrence = self
                        .provenance
                        .occurrences
                        .iter()
                        .find(|o| {
                            o.occurrence_id == construction.occurrence_id
                                && o.definition_id == construction.definition_id
                        })
                        .ok_or_else(|| {
                            invalid("functional construction has no captured source occurrence")
                        })?;
                    if !self.provenance.definitions.iter().any(|d| {
                        d.definition_id == construction.definition_id
                            && d.provenance.source_hash == construction.source_hash
                    }) {
                        return Err(invalid(
                            "functional construction immutable source binding mismatch",
                        ));
                    }
                    self.plan
                        .functional_material_frame
                        .as_ref()
                        .ok_or_else(|| invalid("functional construction has no captured frame"))?
                        .validate_source_pose(construction, &occurrence.pose)?;
                }
                let mut routed_segments = [0u32; 2];
                for path in self.plan.layers.iter().flat_map(|layer| &layer.paths) {
                    let tool = usize::from(job.tool_for_path(path)?);
                    routed_segments[tool] = routed_segments[tool]
                        .checked_add(bundle_segment_count(path)? as u32)
                        .ok_or_else(|| resource("routed model count overflow"))?;
                }
                for (index, tool) in routing.tools.iter().enumerate() {
                    if tool.material_id != job.tools[index].material.id
                        || tool.model_deposition_segments != routed_segments[index]
                        || tool.waste_deposition_segments != self.plan.layers.len() as u32
                        || (tool.outstanding_retraction_mm - job.tools[index].retract_filament_mm)
                            .abs()
                            > 0.000_000_010_001
                    {
                        return Err(invalid(
                            "fixed-dual decoded tool accounting disagrees with captured route",
                        ));
                    }
                }
            }
            _ => {
                return Err(invalid(
                    "verification routing/lifecycle does not match captured workflow",
                ));
            }
        }
        self.program.validate()?;
        let mut object_count = 0usize;
        let mut support_count = 0usize;
        let mut adhesion_count = 0usize;
        let routed = matches!(
            self.provenance.intent.printer.workflow,
            JobWorkflow::FixedDualMarlin { .. }
        );
        for layer in &self.plan.layers {
            for path in &layer.paths {
                let extra = if routed {
                    0
                } else {
                    scarf_prefix_edge_count(
                        self.provenance.intent.recipe.scarf_seam,
                        layer.index,
                        path,
                    )
                };
                let segments = bundle_segment_count(path)? + extra;
                if path.kind.is_support() {
                    support_count += segments;
                } else if path.kind.is_adhesion() {
                    adhesion_count += segments;
                } else {
                    object_count += segments;
                }
            }
        }
        if self.verification.deposition_segments as usize != object_count
            || self.verification.support_deposition_segments as usize != support_count
            || self.verification.adhesion_deposition_segments as usize != adhesion_count
        {
            return Err(invalid(
                "verification/plan object or support segment count mismatch",
            ));
        }
        if self.verification.layer_height
            != LayerHeightAssessment::from_plan(&self.provenance.intent, &self.plan.layers)?
        {
            return Err(invalid(
                "layer-height assessment disagrees with captured intent/schedule",
            ));
        }
        self.summary().validate()?;
        // `SPMB v2` stores path geometry in compact integer columns bounded
        // directly by `encode_bundle` / `decode_bundle`; validate an explicit
        // structural upper bound here without formatting millions of floats to
        // discarded JSON bytes.
        let mut estimated_bytes: usize = 64 * 1024;
        for layer in &self.plan.layers {
            let layer_bytes = layer.paths.len().saturating_mul(64).saturating_add(
                layer
                    .paths
                    .iter()
                    .map(|p| p.points_mm.len().saturating_mul(24))
                    .sum::<usize>(),
            );
            estimated_bytes = estimated_bytes.saturating_add(layer_bytes);
            if estimated_bytes > MAX_MANUFACTURING_BUNDLE_BYTES as usize {
                return Err(resource("manufacturing bundle exceeds declared byte limit"));
            }
        }
        Ok(())
    }
    /// Call after validation; measurements describe stored replay, not physical support.
    pub fn summary(&self) -> ManufacturingSummary {
        ManufacturingSummary {
            layer_height: self.verification.layer_height.clone(),
            layers: self.plan.layers.len() as u32,
            paths: self.plan.layers.iter().map(|l| l.paths.len() as u32).sum(),
            deposition_segments: self.verification.deposition_segments,
            deposited_volume_mm3: self.verification.deposited_volume_mm3,
            filament_length_mm: self.verification.filament_length_mm,
            support_deposition_segments: self.verification.support_deposition_segments,
            support_deposited_volume_mm3: self.verification.support_deposited_volume_mm3,
            support_filament_length_mm: self.verification.support_filament_length_mm,
            adhesion_deposition_segments: self.verification.adhesion_deposition_segments,
            adhesion_filament_length_mm: self.verification.adhesion_filament_length_mm,
            routing: self.verification.routing.clone(),
            software_only: true,
            surface_resolution: SurfaceResolutionTotals::from_records(
                &self.plan.surface_resolution,
            ),
            native_geometry: self.plan.native_geometry.clone(),
            process_resolution: self.plan.process_resolution.clone(),
        }
    }
    /// Match metadata on an already validated bundle; caller checks exact byte hash/size.
    pub fn validate_record(
        &self,
        record: &ManufacturingArtifactRecord,
    ) -> Result<(), ManufacturingError> {
        record.validate()?;
        if self.provenance.input_hash != record.input_hash
            || self.summary() != record.summary
            || self.program != record.program
        {
            return Err(ManufacturingError::new(
                ManufacturingErrorCode::CorruptArtifact,
                "artifact record disagrees with bundle",
            ));
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ManufacturingArtifactRecord {
    pub hash: SourceHash,
    pub input_hash: SourceHash,
    pub byte_count: u32,
    pub summary: ManufacturingSummary,
    pub program: ProgramDescriptor,
}
impl ManufacturingArtifactRecord {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        if self.byte_count == 0 || self.byte_count > MAX_MANUFACTURING_BUNDLE_BYTES {
            return Err(resource("manufacturing artifact size limit exceeded"));
        }
        self.program.validate()?;
        self.summary.validate()
    }
}

/// Bounded inert JSON admission. This does not execute TypeScript or replay G-code.
pub fn decode_intent(bytes: &[u8]) -> Result<ManufacturingIntent, ManufacturingError> {
    if bytes.len() > MAX_INTENT_JSON_BYTES as usize {
        return Err(resource("intent JSON byte limit exceeded"));
    }
    let intent: ManufacturingIntent =
        serde_json::from_slice(bytes).map_err(|e| invalid(&e.to_string()))?;
    intent.validate()?;
    Ok(intent)
}
pub fn decode_bundle(bytes: &[u8]) -> Result<ManufacturingBundle, ManufacturingError> {
    decode_bundle_from(bytes.len() as u64, || bytes)
}
/// Decode a stored bundle of `len` bytes (see [`encode_bundle`]) from fresh
/// sequential readers of the same content, without a raw buffer. Only a bundle
/// that fails the typed parse is read again, to tell an unsupported schema from
/// corruption.
pub fn decode_bundle_from<R: std::io::Read>(
    len: u64,
    mut open: impl FnMut() -> R,
) -> Result<ManufacturingBundle, ManufacturingError> {
    if len == 0 || len > u64::from(MAX_MANUFACTURING_BUNDLE_BYTES) {
        return Err(resource("bundle byte limit exceeded"));
    }
    #[derive(Deserialize)]
    struct BundleVersion {
        schema_version: u32,
    }
    let corrupt = |e: serde_json::Error| {
        ManufacturingError::new(ManufacturingErrorCode::CorruptArtifact, e.to_string())
    };
    let parsed = columns::decode_v2(std::io::BufReader::new(open()), len)?;
    let bundle = match parsed {
        Ok(bundle) => bundle,
        Err((failure, envelope)) => {
            let version: BundleVersion = serde_json::from_slice(&envelope).map_err(corrupt)?;
            if version.schema_version != MANUFACTURING_SCHEMA_VERSION {
                return Err(invalid("unsupported manufacturing bundle schema"));
            }
            return Err(corrupt(failure));
        }
    };
    if bundle.schema_version != MANUFACTURING_SCHEMA_VERSION {
        return Err(invalid("unsupported manufacturing bundle schema"));
    }
    bundle.validate()?;
    Ok(bundle)
}

/// The provenance of a stored bundle, read straight from the `SPMB v2`
/// envelope-first head without scanning or decoding the binary `PlanArena`.
pub fn decode_bundle_provenance_from<R: std::io::Read>(
    len: u64,
    open: impl Fn() -> R,
) -> Result<ManufacturingProvenance, ManufacturingError> {
    if len == 0 || len > u64::from(MAX_MANUFACTURING_BUNDLE_BYTES) {
        return Err(resource("bundle byte limit exceeded"));
    }
    let envelope = || columns::envelope_reader(std::io::BufReader::new(open()), len);
    // The bundle writer's compact field order puts the schema version and the
    // provenance first, so a canonical bundle needs only that prefix read.
    // Anything else takes the whole-envelope parse below.
    if let Some(provenance) = bundle_head_provenance(envelope()?) {
        return Ok(provenance);
    }
    #[derive(Deserialize)]
    struct BundleHead {
        schema_version: u32,
        provenance: ManufacturingProvenance,
    }
    let head: BundleHead = serde_json::from_reader(envelope()?).map_err(|e| {
        ManufacturingError::new(ManufacturingErrorCode::CorruptArtifact, e.to_string())
    })?;
    if head.schema_version != MANUFACTURING_SCHEMA_VERSION {
        return Err(invalid("unsupported manufacturing bundle schema"));
    }
    Ok(head.provenance)
}

/// The provenance of a bundle that starts with the writer's exact
/// `{"schema_version":N,"provenance":` prefix at the current schema.
fn bundle_head_provenance(mut reader: impl std::io::Read) -> Option<ManufacturingProvenance> {
    let mut expect = |text: &[u8]| {
        let mut read = vec![0; text.len()];
        reader.read_exact(&mut read).ok()?;
        (read == text).then_some(())
    };
    let version = MANUFACTURING_SCHEMA_VERSION.to_string();
    expect(b"{\"schema_version\":")?;
    expect(version.as_bytes())?;
    expect(b",\"provenance\":")?;
    serde_json::Deserializer::from_reader(reader)
        .into_iter::<ManufacturingProvenance>()
        .next()?
        .ok()
}

/// Canonical compact JSON of explicit semantic input fields sorted by identity.
/// Revision, allocator, derived artifacts and timing are intentionally excluded.
pub fn input_fingerprint(
    project_id: &ProjectId,
    definitions: &[StoredDefinition],
    occurrences: &[OccurrenceRecord],
    intent: &ManufacturingIntent,
    surface_overlays: &SurfaceOverlays,
    process_document: &ProcessDocument,
) -> Result<SourceHash, ManufacturingError> {
    intent.validate()?;
    surface_overlays
        .validate_targets(definitions, occurrences, u32::MAX)
        .map_err(|e| {
            if e.code == crate::project::ProjectErrorCode::ResourceLimit {
                resource(&e.message)
            } else {
                invalid(&e.message)
            }
        })?;
    process_document
        .validate_targets(definitions, occurrences, u32::MAX, u32::MAX)
        .map_err(|e| {
            if e.code == crate::project::ProjectErrorCode::ResourceLimit {
                resource(&e.message)
            } else {
                invalid(&e.message)
            }
        })?;
    if definitions.len() > MAX_DEFINITIONS as usize || occurrences.len() > MAX_OCCURRENCES as usize
    {
        return Err(resource("input record budget exceeded"));
    }
    let mut defs: Vec<_> = definitions.iter().collect();
    let mut occs: Vec<_> = occurrences.iter().collect();
    defs.sort_unstable_by(|a, b| a.definition_id.cmp(&b.definition_id));
    occs.sort_unstable_by_key(|o| o.occurrence_id);
    let mut ids = BTreeSet::new();
    for def in &defs {
        def.provenance.validate().map_err(|e| invalid(&e.message))?;
        if def.provenance.definition_id() != def.definition_id || !ids.insert(&def.definition_id) {
            return Err(invalid("duplicate or source-inconsistent definition"));
        }
    }
    let mut used = BTreeSet::new();
    let mut previous = None;
    for occ in &occs {
        occ.pose.validate().map_err(|e| invalid(&e.message))?;
        if !ids.contains(&occ.definition_id) || previous == Some(occ.occurrence_id) {
            return Err(invalid(
                "invalid occurrence reference or duplicate identity",
            ));
        }
        previous = Some(occ.occurrence_id);
        used.insert(&occ.definition_id);
    }
    if ids != used {
        return Err(invalid("unreferenced input definition"));
    }
    #[derive(Serialize)]
    struct SemanticInput<'a> {
        schema_version: u32,
        project_id: &'a ProjectId,
        units: ProjectUnits,
        frame: ProjectFrame,
        definitions: Vec<&'a StoredDefinition>,
        occurrences: Vec<&'a OccurrenceRecord>,
        intent: &'a ManufacturingIntent,
        surface_overlays: &'a SurfaceOverlays,
        process_document: &'a ProcessDocument,
    }
    struct HashWriter(Sha256);
    impl std::io::Write for HashWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.update(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let semantic = SemanticInput {
        schema_version: MANUFACTURING_SCHEMA_VERSION,
        project_id,
        units: ProjectUnits::Millimetres,
        frame: ProjectFrame::RightHanded,
        definitions: defs,
        occurrences: occs,
        intent,
        surface_overlays,
        process_document,
    };
    let mut writer = HashWriter(Sha256::new());
    serde_json::to_writer(&mut writer, &semantic).map_err(|e| invalid(&e.to_string()))?;
    let hash: [u8; 32] = writer.0.finalize().into();
    Ok(SourceHash::from_digest(&hash))
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
#[expect(
    clippy::large_enum_variant,
    reason = "Bounded control commands stay inline without per-call heap indirection"
)]
pub enum ManufacturingCommand {
    Get {
        layout_id: crate::project::PrintLayoutId,
        session_id: SessionId,
    },
    SetIntent {
        layout_id: crate::project::PrintLayoutId,
        session_id: SessionId,
        base_revision: ProjectRevision,
        intent: Arc<ManufacturingIntent>,
    },
    EditInteriorPolicy {
        layout_id: crate::project::PrintLayoutId,
        session_id: SessionId,
        base_revision: ProjectRevision,
        edit: InteriorToolPolicyEdit,
    },
    ReviewMaterials {
        layout_id: crate::project::PrintLayoutId,
        session_id: SessionId,
        base_revision: ProjectRevision,
        request: MaterialReviewRequest,
    },
    ApplyMaterialProfile {
        tool_id: Option<String>,
        layout_id: crate::project::PrintLayoutId,
        session_id: SessionId,
        base_revision: ProjectRevision,
        selection: MaterialProfileSelection,
    },
    /// Create a complete intent from the project's printer and a material,
    /// quality and support choice, replacing any current intent (undoable).
    CreateDefaultIntent {
        layout_id: crate::project::PrintLayoutId,
        session_id: SessionId,
        base_revision: ProjectRevision,
        request: DefaultIntentRequest,
    },
    Compile {
        layout_id: crate::project::PrintLayoutId,
        session_id: SessionId,
        base_revision: ProjectRevision,
    },
    EvaluateInteriorPolicy {
        layout_id: crate::project::PrintLayoutId,
        session_id: SessionId,
        base_revision: ProjectRevision,
        opportunity: InteriorPolicyOpportunity,
    },
    EvaluateAlternative {
        layout_id: crate::project::PrintLayoutId,
        session_id: SessionId,
        base_revision: ProjectRevision,
        expected_context_hash: SourceHash,
        intent: Arc<ManufacturingIntent>,
    },
    Preflight {
        layout_id: crate::project::PrintLayoutId,
        session_id: SessionId,
        base_revision: ProjectRevision,
    },
    Inspect {
        layout_id: crate::project::PrintLayoutId,
        session_id: SessionId,
        base_revision: ProjectRevision,
        output: VerificationOutput,
    },
}
impl ManufacturingCommand {
    pub fn layout_id(&self) -> &crate::project::PrintLayoutId {
        match self {
            Self::Get { layout_id, .. }
            | Self::SetIntent { layout_id, .. }
            | Self::EditInteriorPolicy { layout_id, .. }
            | Self::ReviewMaterials { layout_id, .. }
            | Self::ApplyMaterialProfile { layout_id, .. }
            | Self::CreateDefaultIntent { layout_id, .. }
            | Self::Compile { layout_id, .. }
            | Self::EvaluateAlternative { layout_id, .. }
            | Self::EvaluateInteriorPolicy { layout_id, .. }
            | Self::Preflight { layout_id, .. }
            | Self::Inspect { layout_id, .. } => layout_id,
        }
    }
}

#[expect(
    clippy::large_enum_variant,
    reason = "Bounded control replies stay inline; boxing adds an allocation to each operation observation"
)]
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ManufacturingResponse {
    MaterialReview {
        report: MaterialReviewReport,
    },
    Status {
        interior_opportunity: Option<InteriorPolicyOpportunity>,
        info: ProjectInfo,
        context_hash: SourceHash,
        intent: Option<Arc<ManufacturingIntent>>,
        artifact: Option<ManufacturingArtifactRecord>,
        resource: Option<crate::ArtifactView>,
    },
    OperationAccepted {
        operation: crate::NativeOperationView,
    },
    Verified {
        record: ManufacturingArtifactRecord,
        report: VerificationReport,
        resource: crate::ArtifactView,
        provenance: ManufacturingInspectionProvenance,
        replay_display: Option<ReplayDisplayDescriptor>,
        delivery_package: Option<DeliveryPackageDescriptor>,
    },
    Preflight {
        report: PreflightReport,
    },
    Error {
        error: ManufacturingError,
    },
}

#[cfg(test)]
mod tests;
