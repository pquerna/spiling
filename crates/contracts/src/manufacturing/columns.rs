// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0

//! Stored manufacturing bundle (`SPMB v2`): envelope-first framing followed by
//! a SHA-256-verified binary [`PlanArena`] (`SPLA v2`) and packed polygon XY
//! columns.
//!
//! ```text
//! b"SPMB" | revision = 2 (u32)
//! | envelope_len (u64) | arena_len (u64) | xy_count (u64)
//! | envelope JSON [envelope_len bytes]   (layers[i].paths == [], xy rings == count)
//! | PlanArena binary [arena_len bytes]   (SPLA v2: layer-aligned i32 nm pages + SHA-256)
//! | xy_u[xy_count] | xy_v[xy_count]      (f64 LE polygon ring columns)
//! ```
//!
//! Benefits over `SPMB v1`:
//! - Single-pass encoding (no double-walk JSON serialization).
//! - Zero `DepositionPath` JSON in the envelope: all path geometry, widths,
//!   arcs, connectors, and overhangs live exclusively in the binary `PlanArena`.
//! - Envelope-first layout allows `decode_bundle_provenance_from` to read the
//!   provenance prefix immediately without scanning past point pages.
//! - Pre-0.1.0 format evolution: `SPMB v1` is rejected cleanly as an unsupported
//!   revision; no backward reader or shim.

use super::{
    CachedPlanArena, DepositionPath, MAX_MANUFACTURING_BUNDLE_BYTES, ManufacturingBundle,
    ManufacturingError, PlanArena, invalid, resource,
};
use serde::{Serialize, Serializer, de::Error};
use std::cell::RefCell;
use std::io::{self, Read, Write};
use std::sync::Arc;

const MAGIC: &[u8; 4] = b"SPMB";
pub(super) const REVISION: u32 = 2;
pub(super) const HEADER_BYTES: u64 = 4 + 4 + 8 + 8 + 8;

enum Mode {
    /// Single encoding pass: omit `PrintLayer::paths` (written to PlanArena)
    /// and collect polygon `xy` rings into the flat tail column.
    EncodeV2(Vec<[f64; 2]>),
    /// Decoding: hand out `xy` polygon ring columns in document order.
    TakeXy(XySource),
}

struct XySource {
    xy: [Vec<f64>; 2],
    next_xy: usize,
}

thread_local! {
    static MODE: RefCell<Option<Mode>> = const { RefCell::new(None) };
}

/// Restores inline serialization when the scope ends, including on unwind.
struct Scope;
impl Scope {
    fn enter(mode: Mode) -> Self {
        MODE.with(|cell| {
            let mut slot = cell.borrow_mut();
            assert!(slot.is_none(), "bundle column scopes do not nest");
            *slot = Some(mode);
        });
        Scope
    }
    fn exit(self) -> Mode {
        let mode = MODE.with(|cell| cell.borrow_mut().take());
        std::mem::forget(self);
        mode.expect("bundle column scope is active")
    }
}
impl Drop for Scope {
    fn drop(&mut self) {
        MODE.with(|cell| cell.borrow_mut().take());
    }
}

/// Whether the deserializer is decoding a packed `SPMB v2` envelope.
pub(super) fn packed() -> bool {
    MODE.with(|cell| matches!(*cell.borrow(), Some(Mode::TakeXy(_))))
}

/// `serialize_with` for `PrintLayer::paths`: in `SPMB v2` stored encoding,
/// writes an empty `[]` because all path data lives in the binary `PlanArena`.
/// Outside stored encoding (exports, protocol, tests), writes paths inline.
pub(super) fn paths<S: Serializer>(paths: &[DepositionPath], s: S) -> Result<S::Ok, S::Error> {
    let omit = MODE.with(|cell| matches!(*cell.borrow(), Some(Mode::EncodeV2(_))));
    if omit {
        let empty: &[DepositionPath] = &[];
        empty.serialize(s)
    } else {
        paths.serialize(s)
    }
}

/// `serialize_with` for one polygon ring (`DiaphragmPolygonMm`).
pub(super) fn xy<S: Serializer>(ring: &[[f64; 2]], s: S) -> Result<S::Ok, S::Error> {
    let packed = MODE.with(|cell| match &mut *cell.borrow_mut() {
        Some(Mode::EncodeV2(columns)) => {
            columns.extend_from_slice(ring);
            true
        }
        Some(Mode::TakeXy(_)) | None => false,
    });
    if packed {
        s.serialize_u64(ring.len() as u64)
    } else {
        ring.serialize(s)
    }
}

/// `serialize_with` for a polygon's holes: each ring packs on its own.
pub(super) fn xy_rings<S: Serializer>(rings: &[Vec<[f64; 2]>], s: S) -> Result<S::Ok, S::Error> {
    struct Ring<'a>(&'a [[f64; 2]]);
    impl Serialize for Ring<'_> {
        fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
            xy(self.0, s)
        }
    }
    s.collect_seq(rings.iter().map(|ring| Ring(ring)))
}

/// The next ring vertex from the `xy` columns.
pub(super) fn take_xy<E: Error>() -> Result<[f64; 2], E> {
    MODE.with(|cell| match &mut *cell.borrow_mut() {
        Some(Mode::TakeXy(source)) => {
            let i = source.next_xy;
            let [u, v] = &source.xy;
            let point = [*u.get(i)?, *v.get(i)?];
            source.next_xy += 1;
            Some(point)
        }
        _ => None,
    })
    .ok_or_else(|| E::custom("bundle coordinate columns are exhausted"))
}

/// A ring written as its length, read back from the `xy` columns.
pub(super) fn packed_ring<'de, D: serde::Deserializer<'de>>(
    d: D,
    limit: usize,
) -> Result<Vec<[f64; 2]>, D::Error> {
    let count = <u64 as serde::Deserialize>::deserialize(d)?;
    let count = usize::try_from(count)
        .ok()
        .filter(|count| *count <= limit)
        .ok_or_else(|| D::Error::custom("polygon ring limit exceeded"))?;
    let remaining = MODE.with(|cell| match &*cell.borrow() {
        Some(Mode::TakeXy(source)) => (source.xy[0].len() - source.next_xy) as u64,
        _ => 0,
    });
    if count as u64 > remaining {
        return Err(D::Error::custom("bundle coordinate columns are exhausted"));
    }
    (0..count).map(|_| take_xy()).collect()
}

fn corrupt(message: impl Into<String>) -> ManufacturingError {
    ManufacturingError::new(
        super::ManufacturingErrorCode::CorruptArtifact,
        message.into(),
    )
}

#[derive(Clone, Copy)]
pub(super) struct HeaderV2 {
    pub envelope_len: u64,
    pub arena_len: u64,
    pub xy_count: u64,
}

/// Encode a `ManufacturingBundle` in `SPMB v2` in a single pass.
pub fn encode_bundle(bundle: &ManufacturingBundle, out: &mut impl Write) -> io::Result<()> {
    let (envelope, xy) = encode_envelope_and_xy(bundle)?;
    let arena =
        PlanArena::from_layers(&bundle.plan.layers).map_err(|e| io::Error::other(e.to_string()))?;
    let mut arena_bytes = Vec::new();
    arena.encode(&mut arena_bytes)?;
    write_v2_stream(&envelope, &arena_bytes, &xy, out)
}

fn encode_envelope_and_xy(bundle: &ManufacturingBundle) -> io::Result<(Vec<u8>, Vec<[f64; 2]>)> {
    let scope = Scope::enter(Mode::EncodeV2(Vec::new()));
    let mut envelope = Vec::new();
    serde_json::to_writer(&mut envelope, bundle)?;
    let Mode::EncodeV2(xy) = scope.exit() else {
        unreachable!("encode scope returns xy columns");
    };
    Ok((envelope, xy))
}

fn write_v2_stream(
    envelope: &[u8],
    arena_bytes: &[u8],
    xy: &[[f64; 2]],
    out: &mut impl Write,
) -> io::Result<()> {
    out.write_all(MAGIC)?;
    out.write_all(&REVISION.to_le_bytes())?;
    out.write_all(&(envelope.len() as u64).to_le_bytes())?;
    out.write_all(&(arena_bytes.len() as u64).to_le_bytes())?;
    out.write_all(&(xy.len() as u64).to_le_bytes())?;
    out.write_all(envelope)?;
    out.write_all(arena_bytes)?;
    let mut buffer = Vec::with_capacity(64 * 1024);
    for axis in 0..2 {
        for point in xy {
            buffer.extend_from_slice(&point[axis].to_le_bytes());
            if buffer.len() == buffer.capacity() {
                out.write_all(&buffer)?;
                buffer.clear();
            }
        }
        out.write_all(&buffer)?;
        buffer.clear();
    }
    Ok(())
}

/// Test helper: re-encode a stored `SPMB v2` bundle after mutating its JSON envelope.
#[cfg(test)]
pub(super) fn repack_v2_with_envelope(
    bundle: &ManufacturingBundle,
    edit: impl FnOnce(&mut serde_json::Value),
) -> (Vec<u8>, serde_json::Value) {
    let (envelope_bytes, xy) = encode_envelope_and_xy(bundle).unwrap();
    let mut value: serde_json::Value = serde_json::from_slice(&envelope_bytes).unwrap();
    edit(&mut value);
    let edited_envelope = serde_json::to_vec(&value).unwrap();
    let arena = PlanArena::from_layers(&bundle.plan.layers).unwrap();
    let mut arena_bytes = Vec::new();
    arena.encode(&mut arena_bytes).unwrap();
    let mut out = Vec::new();
    write_v2_stream(&edited_envelope, &arena_bytes, &xy, &mut out).unwrap();
    (out, value)
}

/// Test helper: split a stored `SPMB v2` bundle into `(envelope_json_bytes, arena_bytes, xy)`.
#[cfg(test)]
pub(super) fn split_v2(bundle: &ManufacturingBundle) -> (Vec<u8>, Vec<u8>, Vec<[f64; 2]>) {
    let (envelope, xy) = encode_envelope_and_xy(bundle).unwrap();
    let arena = PlanArena::from_layers(&bundle.plan.layers).unwrap();
    let mut arena_bytes = Vec::new();
    arena.encode(&mut arena_bytes).unwrap();
    (envelope, arena_bytes, xy)
}

#[cfg(test)]
pub(super) fn assemble_v2(envelope: &[u8], arena_bytes: &[u8], xy: &[[f64; 2]]) -> Vec<u8> {
    let mut out = Vec::new();
    write_v2_stream(envelope, arena_bytes, xy, &mut out).unwrap();
    out
}

pub(super) fn read_header(
    reader: &mut impl Read,
    len: u64,
) -> Result<HeaderV2, ManufacturingError> {
    let mut header = [0u8; HEADER_BYTES as usize];
    reader
        .read_exact(&mut header)
        .map_err(|_| corrupt("manufacturing bundle header is truncated"))?;
    if &header[..4] != MAGIC {
        return Err(corrupt(
            "manufacturing bundle is not in the stored encoding; recompile the plan",
        ));
    }
    let rev = u32::from_le_bytes(header[4..8].try_into().unwrap());
    if rev != REVISION {
        return Err(invalid("unsupported manufacturing bundle revision"));
    }
    let word = |at: usize| u64::from_le_bytes(header[at..at + 8].try_into().unwrap());
    let envelope_len = word(8);
    let arena_len = word(16);
    let xy_count = word(24);
    let xy_bytes = xy_count
        .checked_mul(16)
        .ok_or_else(|| resource("bundle coordinate columns exceed the bundle"))?;
    let total = HEADER_BYTES
        .checked_add(envelope_len)
        .and_then(|n| n.checked_add(arena_len))
        .and_then(|n| n.checked_add(xy_bytes));
    match total {
        Some(bytes) if bytes == len && envelope_len > 0 && arena_len > 0 => Ok(HeaderV2 {
            envelope_len,
            arena_len,
            xy_count,
        }),
        None => Err(resource("bundle sections exceed the bundle")),
        Some(bytes) if bytes > len => Err(resource("bundle sections exceed the bundle")),
        Some(_) => Err(corrupt("bundle section lengths do not match bundle size")),
    }
}

fn read_column(reader: &mut impl Read, count: usize) -> Result<Vec<f64>, ManufacturingError> {
    let mut values = Vec::new();
    values
        .try_reserve_exact(count)
        .map_err(|_| resource("bundle coordinate allocation refused"))?;
    let mut buffer = [0u8; 64 * 1024];
    let mut remaining = count;
    while remaining > 0 {
        let take = remaining.min(buffer.len() / 8);
        let bytes = &mut buffer[..take * 8];
        reader
            .read_exact(bytes)
            .map_err(|_| corrupt("bundle coordinate columns are truncated"))?;
        for chunk in bytes.as_chunks::<8>().0 {
            let value = f64::from_le_bytes(*chunk);
            if !value.is_finite() {
                return Err(corrupt("bundle coordinate is not finite"));
            }
            values.push(value);
        }
        remaining -= take;
    }
    Ok(values)
}

/// Position `reader` at the start of the `SPMB v2` JSON envelope and return its exact byte length.
pub(super) fn envelope_reader<R: Read>(
    mut reader: R,
    len: u64,
) -> Result<io::Take<R>, ManufacturingError> {
    let header = read_header(&mut reader, len)?;
    Ok(reader.take(header.envelope_len))
}

/// Decode a complete `SPMB v2` bundle: read header, envelope JSON, binary `PlanArena`,
/// and `xy` columns, then parse the envelope and hydrate `plan.layers[i].paths` from
/// `PlanArena` without parsing any path JSON.
pub(super) fn decode_v2<R: Read>(
    mut reader: R,
    len: u64,
) -> Result<Result<ManufacturingBundle, (serde_json::Error, Vec<u8>)>, ManufacturingError> {
    let header = read_header(&mut reader, len)?;
    let envelope_len = usize::try_from(header.envelope_len)
        .ok()
        .filter(|&n| n <= MAX_MANUFACTURING_BUNDLE_BYTES as usize)
        .ok_or_else(|| resource("bundle envelope exceeds byte limit"))?;
    let mut envelope = Vec::new();
    envelope
        .try_reserve_exact(envelope_len)
        .map_err(|_| resource("bundle envelope allocation refused"))?;
    envelope.resize(envelope_len, 0);
    reader
        .read_exact(&mut envelope)
        .map_err(|_| corrupt("bundle envelope is truncated"))?;

    let arena_max = usize::try_from(header.arena_len)
        .ok()
        .filter(|&n| n <= MAX_MANUFACTURING_BUNDLE_BYTES as usize)
        .ok_or_else(|| resource("bundle plan arena exceeds byte limit"))?;
    let mut arena_reader = (&mut reader).take(header.arena_len);
    let arena = PlanArena::decode(&mut arena_reader, arena_max)?;
    if arena_reader.limit() != 0 {
        return Err(corrupt("bundle plan arena has trailing bytes"));
    }

    let xy_count =
        usize::try_from(header.xy_count).map_err(|_| resource("bundle xy count exceeds usize"))?;
    let xy_columns = [
        read_column(&mut reader, xy_count)?,
        read_column(&mut reader, xy_count)?,
    ];

    let scope = Scope::enter(Mode::TakeXy(XySource {
        xy: xy_columns,
        next_xy: 0,
    }));
    let parsed: Result<ManufacturingBundle, serde_json::Error> = {
        let mut json = serde_json::Deserializer::from_slice(&envelope);
        match serde::Deserialize::deserialize(&mut json) {
            Ok(bundle) => match json.end() {
                Ok(()) => Ok(bundle),
                Err(e) => Err(e),
            },
            Err(e) => Err(e),
        }
    };
    let Mode::TakeXy(source) = scope.exit() else {
        unreachable!("take scope returns its xy source");
    };
    match parsed {
        Ok(mut bundle) => {
            if source.next_xy != xy_count {
                return Err(corrupt("bundle coordinate columns are not fully used"));
            }
            arena.hydrate_layers(&mut bundle.plan.layers)?;
            bundle.plan.arena = CachedPlanArena::some(Arc::new(arena));
            Ok(Ok(bundle))
        }
        Err(err) => Ok(Err((err, envelope))),
    }
}
