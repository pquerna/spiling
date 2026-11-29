// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

//! Authoritative integer coordinate and unit system for Spiling manufacturing.
//!
//! One fixed decimal spine governs geometry egress, planar regions, plan arenas,
//! CubeCL compute operators, command emission, replay, and independent verification:
//! - [`Nm`]: `10^-6 mm` (1 nanometre) absolute plate-frame coordinate (`i64`).
//! - [`DispNm`]: `10^-6 mm` signed nanometre displacement/offset (`i64`).
//! - [`LocalNm`]: `10^-6 mm` page-local signed offset (`i32`, `±2.147 m`).
//! - [`WidthNm`]: `10^-6 mm` unsigned bead width (`u32`).
//! - [`CommandUm`]: `10^-3 mm` (1 micrometre) emitted Cartesian G-code X/Y/Z/I/J tick (`i64`).
//! - [`FilamentNm`]: `10^-6 mm` emitted E-word filament tick (`i64`).
//! - [`FeedDeciMmPerMin`]: `0.1 mm/min` emitted F-word feedrate tick (`u32`).
//!
//! All `f64 -> integer` conversions decode the exact IEEE-754 rational value in
//! integer arithmetic with zero intermediate float rounding drift.

use crate::manufacturing::{ManufacturingError, ManufacturingErrorCode};
use serde::{Deserialize, Serialize};
use std::fmt;

/// Nanometres (`10^-6 mm`) per millimetre.
pub const NM_PER_MM: i64 = 1_000_000;
/// Nanometres (`10^-6 mm`) per micrometre (`10^-3 mm`).
pub const NM_PER_UM: i64 = 1_000;
/// Micrometre command ticks (`10^-3 mm`) per millimetre.
pub const UM_PER_MM: i64 = 1_000;
/// Deci-mm/min feedrate ticks per mm/min.
pub const FEED_TICKS_PER_MM_PER_MIN: u32 = 10;

/// Largest safe absolute plate-frame coordinate in nanometres (`2^52` nm = ~4,503 km).
/// Matches `verifier::grid::MAX_XYZ6_TICKS` so differences of any two coordinates fit
/// in `i64` without overflow and remain exactly representable in `f64` when divided.
pub const MAX_NM: i64 = 1i64 << 52;
/// Largest safe absolute command coordinate in micrometres (`MAX_NM / 1_000`).
pub const MAX_COMMAND_UM: i64 = MAX_NM / NM_PER_UM;
/// Largest safe absolute filament coordinate in nanometres (`2^52` nm).
pub const MAX_FILAMENT_NM: i64 = 1i64 << 52;

/// Minimum signed coordinate accepted by `i_overlay::Overlay<i32>` without
/// internal sweep overflow (`-2^30` nm = `-1.073741824 m`).
pub const OVERLAY_I30_MIN: i32 = -(1 << 30);
/// Maximum signed coordinate accepted by `i_overlay::Overlay<i32>` without
/// internal sweep overflow (`2^30 - 1` nm = `+1.073741823 m`).
pub const OVERLAY_I30_MAX: i32 = (1 << 30) - 1;

/// Unit conversion or arithmetic conditioning error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum UnitsError {
    #[error("coordinate or dimension is not finite")]
    NonFinite,
    #[error("coordinate or dimension exceeds the certified integer range")]
    OutOfRange,
    #[error("unsigned dimension cannot be negative")]
    Negative,
    #[error("integer coordinate arithmetic overflow")]
    Overflow,
    #[error("invalid decimal coordinate syntax")]
    InvalidDecimal,
}

impl UnitsError {
    pub fn into_manufacturing_error(self) -> ManufacturingError {
        ManufacturingError::new(
            ManufacturingErrorCode::ProgramCoordinateConditioningFailure,
            self.to_string(),
        )
    }
}

#[derive(Clone, Copy)]
enum RoundMode {
    NearestTiesAway,
    Floor,
    Ceil,
}

/// Exact IEEE-754 `f64` rational conversion to `round(mm * scale)` in `i64`,
/// with no intermediate floating-point rounding.
///
/// Uses a 3-instruction `f64` fast path whenever the product is far enough from
/// any tie or integer boundary that `±0.5 ULP` cannot change the rounded integer;
/// falls back to exact `u128` rational arithmetic near ties, non-finite inputs,
/// or extreme magnitudes. Bit-identical to [`scale_f64_exact_slow`] on all `f64`.
#[inline(always)]
fn scale_f64_exact(mm: f64, scale: u64, max_abs: i64, mode: RoundMode) -> Result<i64, UnitsError> {
    // For |p| <= 2^42 (~4.39e12, > 4 km in nm), 0.5 ULP(p) <= 2^-11 < 0.0005.
    // A guard margin of 0.001 strictly dominates 0.5 ULP(p), so any value
    // outside that band cannot cross a rounding boundary due to the single
    // IEEE-754 rounding in `mm * (scale as f64)`.
    const FAST_LIMIT: f64 = (1i64 << 42) as f64;
    let p = mm * (scale as f64);
    let abs_p = p.abs();
    if abs_p <= FAST_LIMIT && abs_p <= (max_abs as f64 - 1.0) {
        match mode {
            RoundMode::NearestTiesAway => {
                let r = p.round();
                if (p - r).abs() < 0.499 {
                    return Ok(r as i64);
                }
            }
            RoundMode::Floor => {
                let f = p.floor();
                let frac = p - f;
                if frac > 0.001 && frac < 0.999 {
                    return Ok(f as i64);
                }
            }
            RoundMode::Ceil => {
                let c = p.ceil();
                let frac = c - p;
                if frac > 0.001 && frac < 0.999 {
                    return Ok(c as i64);
                }
            }
        }
    }
    scale_f64_exact_slow(mm, scale, max_abs, mode)
}

#[cold]
#[inline(never)]
fn scale_f64_exact_slow(
    mm: f64,
    scale: u64,
    max_abs: i64,
    mode: RoundMode,
) -> Result<i64, UnitsError> {
    let bits = mm.to_bits();
    let neg = (bits >> 63) != 0;
    let exp_bits = ((bits >> 52) & 0x7FF) as i32;
    let frac = bits & ((1u64 << 52) - 1);
    if exp_bits == 0x7FF {
        return Err(UnitsError::NonFinite);
    }
    if exp_bits == 0 && frac == 0 {
        return Ok(0);
    }

    let (sig, exp2): (u128, i32) = if exp_bits == 0 {
        (u128::from(frac), 1 - 1023 - 52)
    } else {
        (u128::from((1u64 << 52) | frac), exp_bits - 1023 - 52)
    };

    // sig < 2^53, scale <= 10^6 < 2^20 => num < 2^73, fits comfortably in u128.
    let num = sig * u128::from(scale);
    let max_u = max_abs as u128;

    let signed: i128 = if exp2 >= 0 {
        let shift = exp2 as u32;
        if shift >= 55 {
            return Err(UnitsError::OutOfRange);
        }
        let mag = num << shift;
        if mag > max_u {
            return Err(UnitsError::OutOfRange);
        }
        if neg { -(mag as i128) } else { mag as i128 }
    } else {
        let shift = (-exp2) as u32;
        if shift >= 128 {
            // Strictly in (0, 2^-55): less than 0.5, nonzero.
            match mode {
                RoundMode::NearestTiesAway => 0,
                RoundMode::Floor => {
                    if neg {
                        -1
                    } else {
                        0
                    }
                }
                RoundMode::Ceil => {
                    if neg {
                        0
                    } else {
                        1
                    }
                }
            }
        } else {
            let quot = num >> shift;
            let mask = (1u128 << shift) - 1;
            let rem = num & mask;
            match mode {
                RoundMode::NearestTiesAway => {
                    let half = 1u128 << (shift - 1);
                    let mag = if rem >= half { quot + 1 } else { quot };
                    if mag > max_u {
                        return Err(UnitsError::OutOfRange);
                    }
                    if neg { -(mag as i128) } else { mag as i128 }
                }
                RoundMode::Floor => {
                    if neg {
                        let mag = if rem > 0 { quot + 1 } else { quot };
                        if mag > max_u {
                            return Err(UnitsError::OutOfRange);
                        }
                        -(mag as i128)
                    } else {
                        if quot > max_u {
                            return Err(UnitsError::OutOfRange);
                        }
                        quot as i128
                    }
                }
                RoundMode::Ceil => {
                    if neg {
                        if quot > max_u {
                            return Err(UnitsError::OutOfRange);
                        }
                        -(quot as i128)
                    } else {
                        let mag = if rem > 0 { quot + 1 } else { quot };
                        if mag > max_u {
                            return Err(UnitsError::OutOfRange);
                        }
                        mag as i128
                    }
                }
            }
        }
    };

    if signed.unsigned_abs() > max_u {
        return Err(UnitsError::OutOfRange);
    }
    Ok(signed as i64)
}

/// Exact signed decimal parser for up to `max_frac_digits` fractional digits,
/// returning integer ticks scaled by `10^max_frac_digits`.
fn parse_scaled_decimal(text: &str, max_frac_digits: u32, max_abs: i64) -> Result<i64, UnitsError> {
    if text.is_empty() {
        return Err(UnitsError::InvalidDecimal);
    }
    let (neg, unsigned) = if let Some(rest) = text.strip_prefix('-') {
        (true, rest)
    } else if let Some(rest) = text.strip_prefix('+') {
        (false, rest)
    } else {
        (false, text)
    };
    if unsigned.is_empty() {
        return Err(UnitsError::InvalidDecimal);
    }
    let (whole_str, frac_str) = match unsigned.split_once('.') {
        Some((w, f)) => {
            if f.contains('.') {
                return Err(UnitsError::InvalidDecimal);
            }
            (w, f)
        }
        None => (unsigned, ""),
    };
    if whole_str.is_empty() && frac_str.is_empty() {
        return Err(UnitsError::InvalidDecimal);
    }
    if !whole_str.bytes().all(|b| b.is_ascii_digit())
        || !frac_str.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(UnitsError::InvalidDecimal);
    }
    let whole: i64 = if whole_str.is_empty() {
        0
    } else {
        whole_str
            .parse::<i64>()
            .map_err(|_| UnitsError::OutOfRange)?
    };
    let frac_len = u32::try_from(frac_str.len()).map_err(|_| UnitsError::OutOfRange)?;
    let pad = max_frac_digits
        .checked_sub(frac_len)
        .ok_or(UnitsError::InvalidDecimal)?;
    let frac: i64 = if frac_str.is_empty() {
        0
    } else {
        frac_str
            .parse::<i64>()
            .map_err(|_| UnitsError::OutOfRange)?
            .checked_mul(10i64.pow(pad))
            .ok_or(UnitsError::OutOfRange)?
    };
    let scale = 10i64.pow(max_frac_digits);
    let mag = whole
        .checked_mul(scale)
        .and_then(|s| s.checked_add(frac))
        .filter(|m| (0..=max_abs).contains(m))
        .ok_or(UnitsError::OutOfRange)?;
    Ok(if neg { -mag } else { mag })
}

/// Write a fixed-decimal signed integer with `decimals` fractional places
/// (e.g. `12345` with `decimals=3` -> `"12.345"`, `-50` -> `"-0.050"`).
fn write_fixed_decimal(
    value: i64,
    scale: i64,
    decimals: usize,
    out: &mut impl fmt::Write,
) -> fmt::Result {
    if value < 0 {
        out.write_char('-')?;
    }
    let mag = value.unsigned_abs();
    let scale_u = scale as u64;
    let whole = mag / scale_u;
    let frac = mag % scale_u;
    write!(out, "{whole}.{frac:0decimals$}")
}

/// Absolute plate-frame coordinate in nanometres (`10^-6 mm`).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct Nm(pub i64);

impl Nm {
    pub const ZERO: Self = Self(0);

    #[inline]
    pub const fn new(raw: i64) -> Result<Self, UnitsError> {
        if raw < -MAX_NM || raw > MAX_NM {
            Err(UnitsError::OutOfRange)
        } else {
            Ok(Self(raw))
        }
    }

    #[inline]
    pub const fn raw(self) -> i64 {
        self.0
    }

    /// Convert millimetres to nanometres (exact rational ties-away-from-zero).
    #[inline]
    pub fn from_mm(mm: f64) -> Result<Self, UnitsError> {
        scale_f64_exact(mm, NM_PER_MM as u64, MAX_NM, RoundMode::NearestTiesAway).map(Self)
    }

    /// Largest nanometre coordinate `<= mm`.
    #[inline]
    pub fn floor_from_mm(mm: f64) -> Result<Self, UnitsError> {
        scale_f64_exact(mm, NM_PER_MM as u64, MAX_NM, RoundMode::Floor).map(Self)
    }

    /// Smallest nanometre coordinate `>= mm`.
    #[inline]
    pub fn ceil_from_mm(mm: f64) -> Result<Self, UnitsError> {
        scale_f64_exact(mm, NM_PER_MM as u64, MAX_NM, RoundMode::Ceil).map(Self)
    }

    /// Exact conversion from an emitted micrometre command coordinate.
    #[inline]
    pub fn from_command_um(um: CommandUm) -> Result<Self, UnitsError> {
        let nm = um.0.checked_mul(NM_PER_UM).ok_or(UnitsError::Overflow)?;
        Self::new(nm)
    }

    /// Parse a decimal millimetre string with up to 6 fractional digits directly into `Nm`.
    #[inline]
    pub fn parse_decimal_mm(text: &str) -> Result<Self, UnitsError> {
        parse_scaled_decimal(text, 6, MAX_NM).map(Self)
    }

    /// Convert to millimetres (`f64`) at display / export / diagnostics boundaries.
    #[inline]
    pub fn to_mm(self) -> f64 {
        self.0 as f64 / (NM_PER_MM as f64)
    }

    /// Project to the emitted 1 µm (`10^-3 mm`) command lattice, rounding ties away from zero.
    #[inline]
    pub const fn to_command_um(self) -> CommandUm {
        let q = self.0 / NM_PER_UM;
        let r = self.0 % NM_PER_UM;
        let rounded = if r >= 500 {
            q + 1
        } else if r <= -500 {
            q - 1
        } else {
            q
        };
        CommandUm(rounded)
    }

    /// Checked addition of a signed displacement.
    #[inline]
    pub const fn checked_add(self, delta: DispNm) -> Option<Self> {
        match self.0.checked_add(delta.0) {
            Some(v) if v >= -MAX_NM && v <= MAX_NM => Some(Self(v)),
            _ => None,
        }
    }

    /// Checked addition of a page-local `i32` nanometre offset.
    #[inline]
    pub const fn checked_add_local(self, delta: LocalNm) -> Option<Self> {
        self.checked_add(DispNm(delta.0 as i64))
    }

    /// Exact displacement `self - other`.
    #[inline]
    pub const fn checked_sub(self, other: Self) -> Option<DispNm> {
        match self.0.checked_sub(other.0) {
            Some(v) => Some(DispNm(v)),
            None => None,
        }
    }

    /// Local offset relative to `origin`, if it fits in `i32`.
    #[inline]
    pub fn local_from(self, origin: Self) -> Option<LocalNm> {
        let d = self.0.checked_sub(origin.0)?;
        i32::try_from(d).ok().map(LocalNm)
    }
}

/// Signed nanometre displacement or delta (`10^-6 mm`).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct DispNm(pub i64);

impl DispNm {
    pub const ZERO: Self = Self(0);

    #[inline]
    pub const fn raw(self) -> i64 {
        self.0
    }

    #[inline]
    pub fn from_mm(mm: f64) -> Result<Self, UnitsError> {
        scale_f64_exact(mm, NM_PER_MM as u64, MAX_NM, RoundMode::NearestTiesAway).map(Self)
    }

    #[inline]
    pub fn floor_from_mm(mm: f64) -> Result<Self, UnitsError> {
        scale_f64_exact(mm, NM_PER_MM as u64, MAX_NM, RoundMode::Floor).map(Self)
    }

    #[inline]
    pub fn ceil_from_mm(mm: f64) -> Result<Self, UnitsError> {
        scale_f64_exact(mm, NM_PER_MM as u64, MAX_NM, RoundMode::Ceil).map(Self)
    }

    #[inline]
    pub fn to_mm(self) -> f64 {
        self.0 as f64 / (NM_PER_MM as f64)
    }

    #[inline]
    pub fn to_local(self) -> Option<LocalNm> {
        i32::try_from(self.0).ok().map(LocalNm)
    }

    #[inline]
    pub const fn in_overlay_i30(self) -> bool {
        self.0 >= OVERLAY_I30_MIN as i64 && self.0 <= OVERLAY_I30_MAX as i64
    }

    #[inline]
    pub const fn checked_add(self, rhs: Self) -> Option<Self> {
        match self.0.checked_add(rhs.0) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    #[inline]
    pub const fn checked_sub(self, rhs: Self) -> Option<Self> {
        match self.0.checked_sub(rhs.0) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    #[inline]
    pub const fn checked_neg(self) -> Option<Self> {
        match self.0.checked_neg() {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }
}

/// Signed page-local or region-local offset in nanometres (`i32`, `±2.147 m`).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct LocalNm(pub i32);

impl LocalNm {
    pub const ZERO: Self = Self(0);

    #[inline]
    pub const fn raw(self) -> i32 {
        self.0
    }

    /// Whether this local coordinate lies within `i_overlay::Overlay<i32>`'s
    /// documented safe input interval `[-2^30, 2^30 - 1]`.
    #[inline]
    pub const fn in_overlay_i30(self) -> bool {
        self.0 >= OVERLAY_I30_MIN && self.0 <= OVERLAY_I30_MAX
    }

    #[inline]
    pub const fn as_disp(self) -> DispNm {
        DispNm(self.0 as i64)
    }
}

/// Unsigned nanometre bead width (`u32`, up to `4.294 m`).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct WidthNm(pub u32);

impl WidthNm {
    pub const ZERO: Self = Self(0);

    #[inline]
    pub const fn raw(self) -> u32 {
        self.0
    }

    #[inline]
    pub fn from_mm(mm: f64) -> Result<Self, UnitsError> {
        if !mm.is_finite() {
            return Err(UnitsError::NonFinite);
        }
        if mm < 0.0 {
            return Err(UnitsError::Negative);
        }
        let nm = scale_f64_exact(
            mm,
            NM_PER_MM as u64,
            i64::from(u32::MAX),
            RoundMode::NearestTiesAway,
        )?;
        u32::try_from(nm)
            .map(Self)
            .map_err(|_| UnitsError::OutOfRange)
    }

    #[inline]
    pub fn to_mm(self) -> f64 {
        f64::from(self.0) / (NM_PER_MM as f64)
    }

    /// Floor half-width in nanometres.
    #[inline]
    pub const fn half_nm(self) -> i64 {
        (self.0 as i64) / 2
    }
}

/// Deduplicated index into a `PlanArena`'s `HeightTable`.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct HeightId(pub u32);

/// Stable identifier of a build-plate coordinate frame.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct PlateFrameId(pub u64);

/// Emitted Cartesian G-code X/Y/Z/I/J coordinate in micrometres (`10^-3 mm`).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct CommandUm(pub i64);

impl CommandUm {
    pub const ZERO: Self = Self(0);

    #[inline]
    pub const fn new(raw: i64) -> Result<Self, UnitsError> {
        if raw < -MAX_COMMAND_UM || raw > MAX_COMMAND_UM {
            Err(UnitsError::OutOfRange)
        } else {
            Ok(Self(raw))
        }
    }

    #[inline]
    pub const fn raw(self) -> i64 {
        self.0
    }

    /// Round a nanometre coordinate to the nearest micrometre (ties away from zero).
    #[inline]
    pub const fn from_nm(nm: Nm) -> Self {
        nm.to_command_um()
    }

    /// Convert millimetres to micrometre command ticks (exact rational ties-away-from-zero).
    #[inline]
    pub fn from_mm(mm: f64) -> Result<Self, UnitsError> {
        scale_f64_exact(
            mm,
            UM_PER_MM as u64,
            MAX_COMMAND_UM,
            RoundMode::NearestTiesAway,
        )
        .map(Self)
    }

    #[inline]
    pub fn to_nm(self) -> Result<Nm, UnitsError> {
        Nm::from_command_um(self)
    }

    #[inline]
    pub fn to_mm(self) -> f64 {
        self.0 as f64 / (UM_PER_MM as f64)
    }

    /// Exact verification agreement between a planned `Nm` coordinate and an
    /// independently decoded `CommandUm` coordinate (no float epsilon).
    #[inline]
    pub const fn agrees_with_nm(self, planned: Nm) -> bool {
        planned.to_command_um().0 == self.0
    }

    /// Parse a decimal millimetre G-code word with up to 3 fractional digits.
    #[inline]
    pub fn parse_decimal_mm(text: &str) -> Result<Self, UnitsError> {
        parse_scaled_decimal(text, 3, MAX_COMMAND_UM).map(Self)
    }

    /// Write the exact 3-decimal G-code representation without floating-point formatting.
    #[inline]
    pub fn write_decimal_mm(self, out: &mut impl fmt::Write) -> fmt::Result {
        write_fixed_decimal(self.0, UM_PER_MM, 3, out)
    }

    /// Format the exact 3-decimal G-code representation.
    pub fn format_decimal_mm(self) -> String {
        let mut s = String::with_capacity(16);
        let _ = self.write_decimal_mm(&mut s);
        s
    }
}

/// Emitted filament extrusion E-word in nanometres of filament (`10^-6 mm`).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct FilamentNm(pub i64);

impl FilamentNm {
    pub const ZERO: Self = Self(0);

    #[inline]
    pub const fn raw(self) -> i64 {
        self.0
    }

    #[inline]
    pub fn from_mm(mm: f64) -> Result<Self, UnitsError> {
        scale_f64_exact(
            mm,
            NM_PER_MM as u64,
            MAX_FILAMENT_NM,
            RoundMode::NearestTiesAway,
        )
        .map(Self)
    }

    #[inline]
    pub fn to_mm(self) -> f64 {
        self.0 as f64 / (NM_PER_MM as f64)
    }

    #[inline]
    pub fn parse_decimal_mm(text: &str) -> Result<Self, UnitsError> {
        parse_scaled_decimal(text, 6, MAX_FILAMENT_NM).map(Self)
    }

    #[inline]
    pub fn write_decimal_mm(self, out: &mut impl fmt::Write) -> fmt::Result {
        write_fixed_decimal(self.0, NM_PER_MM, 6, out)
    }

    pub fn format_decimal_mm(self) -> String {
        let mut s = String::with_capacity(20);
        let _ = self.write_decimal_mm(&mut s);
        s
    }
}

/// Emitted feedrate F-word in `0.1 mm/min` (`1` decimal place).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct FeedDeciMmPerMin(pub u32);

impl FeedDeciMmPerMin {
    pub const ZERO: Self = Self(0);

    #[inline]
    pub const fn raw(self) -> u32 {
        self.0
    }

    #[inline]
    pub fn from_mm_per_min(mm_per_min: f64) -> Result<Self, UnitsError> {
        if !mm_per_min.is_finite() {
            return Err(UnitsError::NonFinite);
        }
        if mm_per_min < 0.0 {
            return Err(UnitsError::Negative);
        }
        let ticks = scale_f64_exact(
            mm_per_min,
            u64::from(FEED_TICKS_PER_MM_PER_MIN),
            i64::from(u32::MAX),
            RoundMode::NearestTiesAway,
        )?;
        u32::try_from(ticks)
            .map(Self)
            .map_err(|_| UnitsError::OutOfRange)
    }

    #[inline]
    pub fn to_mm_per_min(self) -> f64 {
        f64::from(self.0) / f64::from(FEED_TICKS_PER_MM_PER_MIN)
    }

    #[inline]
    pub fn write_decimal(self, out: &mut impl fmt::Write) -> fmt::Result {
        write_fixed_decimal(
            i64::from(self.0),
            i64::from(FEED_TICKS_PER_MM_PER_MIN),
            1,
            out,
        )
    }

    pub fn format_decimal(self) -> String {
        let mut s = String::with_capacity(12);
        let _ = self.write_decimal(&mut s);
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nm_from_mm_handles_specials_ties_and_subnormals() {
        assert_eq!(Nm::from_mm(0.0).unwrap(), Nm(0));
        assert_eq!(Nm::from_mm(-0.0).unwrap(), Nm(0));
        assert_eq!(Nm::from_mm(1.0).unwrap(), Nm(1_000_000));
        assert_eq!(Nm::from_mm(-12.345678).unwrap(), Nm(-12_345_678));

        // Exact binary half-way values: 0.5 * 2^-n is exact in f64;
        // 0.000_000_5 is NOT exact in f64, test exact dyadic tie:
        // 1/8 mm = 0.125 mm = 125_000 nm exact.
        assert_eq!(Nm::from_mm(0.125).unwrap(), Nm(125_000));
        // 1 / 2^21 mm = 4.76837158203125e-7 mm = 0.4768... nm -> rounds to 0, ceil = 1, floor = 0.
        let tiny_pos = 2.0_f64.powi(-21);
        assert_eq!(Nm::from_mm(tiny_pos).unwrap(), Nm(0));
        assert_eq!(Nm::floor_from_mm(tiny_pos).unwrap(), Nm(0));
        assert_eq!(Nm::ceil_from_mm(tiny_pos).unwrap(), Nm(1));
        assert_eq!(Nm::floor_from_mm(-tiny_pos).unwrap(), Nm(-1));
        assert_eq!(Nm::ceil_from_mm(-tiny_pos).unwrap(), Nm(0));

        // Subnormal f64: positive -> 0 nearest, 0 floor, 1 ceil; negative -> -1 floor, 0 ceil.
        let sub = f64::from_bits(1);
        assert_eq!(Nm::from_mm(sub).unwrap(), Nm(0));
        assert_eq!(Nm::floor_from_mm(sub).unwrap(), Nm(0));
        assert_eq!(Nm::ceil_from_mm(sub).unwrap(), Nm(1));
        assert_eq!(Nm::floor_from_mm(-sub).unwrap(), Nm(-1));
        assert_eq!(Nm::ceil_from_mm(-sub).unwrap(), Nm(0));

        // Non-finite and out-of-range rejected.
        assert_eq!(Nm::from_mm(f64::NAN), Err(UnitsError::NonFinite));
        assert_eq!(Nm::from_mm(f64::INFINITY), Err(UnitsError::NonFinite));
        assert_eq!(Nm::from_mm(f64::NEG_INFINITY), Err(UnitsError::NonFinite));
        assert_eq!(Nm::from_mm(1e15), Err(UnitsError::OutOfRange));
        assert_eq!(Nm::from_mm(-1e15), Err(UnitsError::OutOfRange));
    }

    #[test]
    fn command_um_ties_away_and_exact_agreement() {
        assert_eq!(Nm(0).to_command_um(), CommandUm(0));
        assert_eq!(Nm(499).to_command_um(), CommandUm(0));
        assert_eq!(Nm(500).to_command_um(), CommandUm(1));
        assert_eq!(Nm(-499).to_command_um(), CommandUm(0));
        assert_eq!(Nm(-500).to_command_um(), CommandUm(-1));
        assert_eq!(Nm(12_345_500).to_command_um(), CommandUm(12_346));
        assert_eq!(Nm(-12_345_500).to_command_um(), CommandUm(-12_346));

        assert!(CommandUm(12_346).agrees_with_nm(Nm(12_345_500)));
        assert!(CommandUm(12_346).agrees_with_nm(Nm(12_346_499)));
        assert!(!CommandUm(12_346).agrees_with_nm(Nm(12_346_500)));
        assert!(!CommandUm(12_346).agrees_with_nm(Nm(12_345_499)));
    }

    #[test]
    fn decimal_parsing_and_formatting_roundtrip_without_float() {
        for (text, expected) in [
            ("0", 0),
            ("0.000", 0),
            ("-0.000", 0),
            ("12.345", 12_345),
            ("-0.05", -50),
            ("+3.1", 3_100),
            (".5", 500),
            ("-.005", -5),
        ] {
            let parsed = CommandUm::parse_decimal_mm(text).unwrap();
            assert_eq!(parsed, CommandUm(expected), "text={text}");
        }
        assert_eq!(CommandUm(-50).format_decimal_mm(), "-0.050");
        assert_eq!(CommandUm(12_345).format_decimal_mm(), "12.345");
        assert_eq!(CommandUm(0).format_decimal_mm(), "0.000");

        assert_eq!(
            CommandUm::parse_decimal_mm("1.2345"),
            Err(UnitsError::InvalidDecimal)
        );
        assert_eq!(
            CommandUm::parse_decimal_mm(""),
            Err(UnitsError::InvalidDecimal)
        );
        assert_eq!(
            CommandUm::parse_decimal_mm("1.2.3"),
            Err(UnitsError::InvalidDecimal)
        );

        assert_eq!(Nm::parse_decimal_mm("-12.345678").unwrap(), Nm(-12_345_678));
        assert_eq!(FilamentNm(1_000_005).format_decimal_mm(), "1.000005");
        assert_eq!(FilamentNm(-5).format_decimal_mm(), "-0.000005");
        assert_eq!(
            FeedDeciMmPerMin::from_mm_per_min(1200.5)
                .unwrap()
                .format_decimal(),
            "1200.5"
        );
    }

    #[test]
    fn local_and_overlay_i30_bounds() {
        assert!(LocalNm(OVERLAY_I30_MIN).in_overlay_i30());
        assert!(LocalNm(OVERLAY_I30_MAX).in_overlay_i30());
        assert!(!LocalNm(OVERLAY_I30_MIN - 1).in_overlay_i30());
        assert!(!LocalNm(OVERLAY_I30_MAX + 1).in_overlay_i30());
        assert_eq!(WidthNm::from_mm(0.45).unwrap(), WidthNm(450_000));
        assert_eq!(WidthNm::from_mm(-0.1), Err(UnitsError::Negative));
    }

    #[test]
    fn fast_path_scale_f64_matches_exact_slow_path_bit_for_bit() {
        let mut samples = vec![
            0.0,
            -0.0,
            f64::MIN_POSITIVE,
            -f64::MIN_POSITIVE,
            f64::from_bits(1),
            -f64::from_bits(1),
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            1e9,
            -1e9,
            1e10,
            -1e10,
            169.2755,
            -169.2755,
            169.2755_f64.next_up(),
            169.2755_f64.next_down(),
            0.0005,
            -0.0005,
            0.0005_f64.next_up(),
            0.0005_f64.next_down(),
            0.000_000_5,
            -0.000_000_5,
        ];
        // Sweep across ties, near-ties, and pseudo-random coordinates.
        let mut state: u64 = 0x1234_5678_9ABC_DEF0;
        for i in -5000..=5000 {
            let base = i as f64 * 0.0005;
            samples.push(base);
            samples.push(base.next_up());
            samples.push(base.next_down());
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            let frac = (state >> 11) as f64 * (1.0 / (1u64 << 53) as f64);
            samples.push((frac - 0.5) * 4000.0);
        }
        for (scale, max_abs) in [(1_000u64, MAX_NM / 1_000), (1_000_000u64, MAX_NM)] {
            for mode in [
                RoundMode::NearestTiesAway,
                RoundMode::Floor,
                RoundMode::Ceil,
            ] {
                for &mm in &samples {
                    assert_eq!(
                        scale_f64_exact(mm, scale, max_abs, mode),
                        scale_f64_exact_slow(mm, scale, max_abs, mode),
                        "mismatch for mm={mm:?} scale={scale}"
                    );
                }
            }
        }
    }
}
