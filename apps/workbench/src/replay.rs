// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

//! Projection of validated SPLR7 events, never a machine-program parser.
pub mod beads;
mod records;
pub mod seams;
pub mod table;
pub mod upload;
const METADATA_BYTES: usize = 16_384;
use glam::DVec3;
use spiling_contracts::manufacturing::*;
use std::{collections::BTreeMap, ops::Range, sync::Arc};

/// Scheduled layer of one checked SPLR record.
fn record_layer(record: &[u8]) -> u32 {
    u32::from_le_bytes(
        record[REPLAY_LAYER_OFFSET..REPLAY_LAYER_OFFSET + 4]
            .try_into()
            .unwrap(),
    )
}
/// Active tool of one checked SPLR record.
fn record_tool(record: &[u8]) -> u32 {
    u32::from(u16::from_le_bytes(
        record[REPLAY_TOOL_OFFSET..REPLAY_TOOL_OFFSET + 2]
            .try_into()
            .unwrap(),
    ))
}

#[repr(C)]
#[derive(Debug, Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Vertex {
    pub position: [f32; 3],
    pub color: [f32; 3],
}
#[derive(Debug)]
pub struct Batch {
    pub kind: u8,
    pub tool: u32,
    pub points: bool,
    pub seam: bool,
    pub instances: Arc<table::Table>,
    pub events: Arc<Vec<(u32, u32)>>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorMode {
    #[default]
    Role,
    Speed,
    Flow,
    LayerTime,
    Width,
}
impl ColorMode {
    pub const ALL: [Self; 5] = [
        Self::Role,
        Self::Speed,
        Self::Flow,
        Self::LayerTime,
        Self::Width,
    ];
    pub const fn label(self) -> &'static str {
        match self {
            Self::Role => "Role",
            Self::Speed => "Speed",
            Self::Flow => "Flow",
            Self::LayerTime => "Layer time",
            Self::Width => "Bead width",
        }
    }
    pub const fn unit(self) -> &'static str {
        match self {
            Self::Role => "",
            Self::Speed => "mm/s",
            Self::Flow => "mm³/s",
            Self::LayerTime => "s",
            Self::Width => "mm",
        }
    }
    /// Bit shift in `beads::Instance::class` for this channel's 4-bit bucket.
    pub const fn shift(self) -> u32 {
        match self {
            Self::Role => 0,
            Self::Speed => 12,
            Self::Flow => 16,
            Self::LayerTime => 20,
            Self::Width => 24,
        }
    }
}

/// Verified min/max physical telemetry ranges derived directly from SPLR7 records.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct XRayStatistics {
    pub speed_mm_s: [f32; 2],
    pub flow_mm3_s: [f32; 2],
    pub layer_time_s: [f32; 2],
    pub width_mm: [f32; 2],
}
impl Default for XRayStatistics {
    fn default() -> Self {
        Self {
            speed_mm_s: [f32::INFINITY, f32::NEG_INFINITY],
            flow_mm3_s: [f32::INFINITY, f32::NEG_INFINITY],
            layer_time_s: [f32::INFINITY, f32::NEG_INFINITY],
            width_mm: [f32::INFINITY, f32::NEG_INFINITY],
        }
    }
}
impl XRayStatistics {
    pub fn range(self, mode: ColorMode) -> Option<[f32; 2]> {
        let r = match mode {
            ColorMode::Role => return None,
            ColorMode::Speed => self.speed_mm_s,
            ColorMode::Flow => self.flow_mm3_s,
            ColorMode::LayerTime => self.layer_time_s,
            ColorMode::Width => self.width_mm,
        };
        (r[0].is_finite() && r[1].is_finite() && r[0] <= r[1]).then_some(r)
    }
}

/// 16-stop perceptual blue -> cyan -> green -> amber -> red ramp for X-Ray channels.
pub const XRAY_RAMP: [u32; 16] = [
    0x2B4C7E, 0x26639C, 0x1E7BB0, 0x1A93B2, 0x22AA9E, 0x3DBD82, 0x66CC66, 0x96D64E, 0xC4DA3E,
    0xE8CF36, 0xF5B532, 0xF5932E, 0xEE6F2D, 0xDF4B2E, 0xC92B34, 0xA8163B,
];

pub fn xray_ramp_color(bucket: usize) -> egui::Color32 {
    crate::ui::rgb(XRAY_RAMP[bucket.min(15)])
}

pub(crate) fn quantize_xray_bucket(value: f32, range: [f32; 2]) -> u32 {
    if !value.is_finite() || !range[0].is_finite() || !range[1].is_finite() {
        return 0;
    }
    let span = range[1] - range[0];
    if span <= 1e-6 {
        return 7;
    }
    (((value - range[0]) / span).clamp(0.0, 1.0) * 15.0).round() as u32
}

#[derive(Debug)]
pub struct Replay {
    pub origin: DVec3,
    pub layer_windows: Vec<Range<u32>>,
    pub event_count: u32,
    pub batches: Vec<Batch>,
    pub seams: Vec<seams::SeamStart>,
    pub owned_bytes: usize,
    pub beads: Result<beads::Beads, String>,
    pub x_ray: XRayStatistics,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct View {
    pub layer: Option<u32>,
    /// Inclusive upper layer; None preserves single-layer selection.
    pub layer_end: Option<u32>,
    /// Dim unselected deposited paths, independent of selected-layer playback.
    pub context: bool,
    pub events: u32,
    pub travels: bool,
    pub pressure: bool,
    pub source: bool,
    pub visible: bool,
    pub material: bool,
    pub beads: bool,
    pub seams: bool,
    pub selected_seam: Option<u32>,
    pub role: Option<u8>,
    pub tool: Option<u32>,
    pub color_mode: ColorMode,
}
impl Default for View {
    fn default() -> Self {
        Self {
            layer: None,
            layer_end: None,
            context: true,
            events: u32::MAX,
            travels: true,
            pressure: false,
            source: false,
            visible: true,
            material: false,
            beads: true,
            seams: false,
            selected_seam: None,
            role: None,
            tool: None,
            color_mode: ColorMode::Role,
        }
    }
}
#[derive(Clone, Copy)]
pub struct RolePresentation {
    pub label: &'static str,
    graphite: u32,
    paper: u32,
}
impl RolePresentation {
    pub fn color(self, dark: bool) -> egui::Color32 {
        crate::ui::rgb(if dark { self.graphite } else { self.paper })
    }
}

const fn role(label: &'static str, graphite: u32, paper: u32) -> RolePresentation {
    RolePresentation {
        label,
        graphite,
        paper,
    }
}

/// Indexed by the checked packed replay role, shared by the legend and renderer.
pub const ROLES: [RolePresentation; 16] = [
    role("Travel", 0x8C9BA9, 0x596A7A),
    role("Perimeter", 0xFFBD7A, 0x934704),
    role("Solid", 0xA9C1D0, 0x425F76),
    role("Bottom skin", 0xAD9EDC, 0x584581),
    role("Top skin", 0xC8DBEA, 0x354E66),
    role("Sparse", 0x62CCBA, 0x17685D),
    role("Lifecycle travel", 0xBDC8D2, 0x465664),
    role("Prime", 0xE6CB8C, 0x72561B),
    role("Bridge", 0xFFE07A, 0x755600),
    role("Support", 0x8AAEFF, 0x294F9A),
    role("Support interface", 0xBD9BF2, 0x623C91),
    role("Retract", 0xE4A8C0, 0x803557),
    role("Unretract", 0xF4CEDD, 0x943D66),
    role("Separator wall", 0xEAE0CB, 0x665B42),
    role("Tool epoch", 0xE7BFEC, 0x773C85),
    role("Skirt, brim, waste", 0xD2BE94, 0x6B552B),
];
fn event_range(
    events: &[(u32, u32)],
    kind: u8,
    tool: u32,
    view: View,
    vertices: usize,
) -> Range<u32> {
    if !view.visible
        || (!view.travels && matches!(kind, 0 | 6))
        || (!view.pressure && matches!(kind, 11 | 12))
        || view.role.is_some_and(|role| role != kind)
        || view.tool.is_some_and(|selected| selected != tool)
    {
        return 0..0;
    }
    // Lifecycle events can share a role/tool batch with body commands. Exclude
    // leading/trailing unattributed sentinels before searching ordered layers,
    // while retaining batch offsets and global command ordinals.
    let (offset, events) = if view.layer.is_some() {
        let first = events
            .iter()
            .position(|(_, l)| *l != REPLAY_LIFECYCLE_LAYER)
            .unwrap_or(events.len());
        let last = events
            .iter()
            .rposition(|(_, l)| *l != REPLAY_LIFECYCLE_LAYER)
            .map_or(first, |i| i + 1);
        (first, &events[first..last])
    } else {
        (0, events)
    };
    let start = offset
        + view
            .layer
            .map_or(0, |layer| events.partition_point(|(_, l)| *l < layer));
    let end = offset
        + events.partition_point(|(event, layer)| {
            *event < view.events
                && view
                    .layer
                    .is_none_or(|l| *layer <= view.layer_end.unwrap_or(l).max(l))
        });
    (start * vertices) as u32..(end.max(start) * vertices) as u32
}
impl Batch {
    /// Borrow at most two ranges from existing checked centerlines. Context shows
    /// complete unselected deposition, never travels, pressure or lifecycle events.
    /// Role/tool filters still apply; command progress belongs to the selection.
    pub fn context_ranges(&self, view: View) -> [Range<u32>; 2] {
        let Some(lower) = view.layer else {
            return [0..0, 0..0];
        };
        if self.seam || !view.context || !matches!(self.kind, 1..=5 | 8..=10 | 13 | 15) {
            return [0..0, 0..0];
        }
        let upper = view.layer_end.unwrap_or(lower).max(lower);
        let other = View {
            events: u32::MAX,
            ..view
        };
        [
            if lower > 0 {
                self.range(View {
                    layer: Some(0),
                    layer_end: Some(lower - 1),
                    ..other
                })
            } else {
                0..0
            },
            if upper < REPLAY_LIFECYCLE_LAYER - 1 {
                self.range(View {
                    layer: Some(upper + 1),
                    layer_end: Some(REPLAY_LIFECYCLE_LAYER - 1),
                    ..other
                })
            } else {
                0..0
            },
        ]
    }
    pub fn range(&self, view: View) -> Range<u32> {
        if self.seam && !view.seams {
            return 0..0;
        }
        event_range(&self.events, self.kind, self.tool, view, 1)
    }
}

impl Replay {
    /// First actual deposition in the selection, using its existing start vertex.
    /// Context, travel, startup priming and stationary events are not path starts.
    pub fn toolpath_start(&self, view: View) -> Option<(usize, u32)> {
        self.batches
            .iter()
            .enumerate()
            .filter(|(_, batch)| {
                !batch.points && !batch.seam && matches!(batch.kind, 1..=5 | 8..=10 | 13 | 15)
            })
            .filter_map(|(index, batch)| {
                let range = batch.range(view);
                (!range.is_empty()).then(|| {
                    let event = batch.events[range.start as usize].0;
                    (event, index, range.start)
                })
            })
            .min_by_key(|(event, _, _)| *event)
            .map(|(_, batch, vertex)| (batch, vertex))
    }

    pub fn project(
        bytes: &[u8],
        descriptor: &ReplayDisplayDescriptor,
        origin: DVec3,
    ) -> Result<Self, String> {
        let source =
            spiling_chunks::ChunkSource::from_slice(bytes, u64::from(MAX_REPLAY_DISPLAY_BYTES))
                .map_err(|e| e.to_string())?;
        Self::project_document(&source, descriptor, origin)
    }
    pub fn project_document(
        source: &spiling_chunks::ChunkSource,
        descriptor: &ReplayDisplayDescriptor,
        origin: DVec3,
    ) -> Result<Self, String> {
        Self::project_document_with_budget(source, descriptor, origin, table::available_growth())
    }
    fn project_document_with_budget(
        source: &spiling_chunks::ChunkSource,
        descriptor: &ReplayDisplayDescriptor,
        origin: DVec3,
        resident: usize,
    ) -> Result<Self, String> {
        let _preparation = crate::performance::span("replay_projection");
        validate_replay_reader(source.reader(), descriptor).map_err(|e| e.to_string())?;
        let count = descriptor.info.event_count as usize;
        let records = records::Records::new(source.clone(), count);
        let mut seam_counts = BTreeMap::<(usize, u8, u32), usize>::new();
        seams::scan_records(&records, |start| {
            *seam_counts
                .entry((
                    start.first_event as usize / REPLAY_PAGE_EVENTS as usize,
                    start.role,
                    start.tool,
                ))
                .or_default() += 1
        })?;
        let seam_count: usize = seam_counts.values().sum();
        let record = |i: usize| records.get(i);
        let point = |i: usize| -> Result<[f32; 3], String> {
            let r = record(i)?;
            let p = DVec3::new(
                f64::from_le_bytes(r[0..8].try_into().unwrap()),
                f64::from_le_bytes(r[8..16].try_into().unwrap()),
                f64::from_le_bytes(r[16..24].try_into().unwrap()),
            ) - origin;
            let f = p.as_vec3();
            if !p.is_finite() || !f.is_finite() || (f.as_dvec3() - p).length() > 0.001 {
                return Err("Replay projection exceeds 0.001 mm".into());
            }
            Ok(f.to_array())
        };
        let envelope = beads::Beads::project_records(&records, origin);
        let facets = envelope.as_ref().map_or(0, |b| b.facets);
        let retain = count.saturating_add(seam_count).saturating_mul(2 * 36 + 8) <= resident;
        let backing = if retain {
            None
        } else {
            Some(spiling_chunks::Spool::new().map_err(|e| e.to_string())?)
        };
        let mut counts = BTreeMap::<(usize, u8, u32, bool), usize>::new();
        let mut layer_windows = vec![0..0; descriptor.info.layer_count as usize];
        let mut layer_times = vec![0.0_f64; descriptor.info.layer_count as usize];
        let mut speed_range = [f32::INFINITY, f32::NEG_INFINITY];
        let mut flow_range = [f32::INFINITY, f32::NEG_INFINITY];
        let mut width_range = [f32::INFINITY, f32::NEG_INFINITY];
        let mut prev_pos: Option<[f64; 3]> = None;
        for i in 0..count {
            let r = record(i)?;
            let kind = r[46];
            let layer = record_layer(&r);
            let pos = [
                f64::from_le_bytes(r[0..8].try_into().unwrap()),
                f64::from_le_bytes(r[8..16].try_into().unwrap()),
                f64::from_le_bytes(r[16..24].try_into().unwrap()),
            ];
            if layer != REPLAY_LIFECYCLE_LAYER {
                let range = &mut layer_windows[layer as usize];
                if range.start == range.end {
                    range.start = i as u32;
                }
                range.end = i as u32 + 1;
            }
            if matches!(kind, 1..=5 | 8..=10 | 13 | 15) {
                let feed_mm_s = f64::from_le_bytes(r[32..40].try_into().unwrap()) / 60.0;
                let width = f64::from_le_bytes(r[48..56].try_into().unwrap());
                let height = f64::from_le_bytes(r[64..72].try_into().unwrap())
                    - f64::from_le_bytes(r[56..64].try_into().unwrap());
                if feed_mm_s.is_finite() && feed_mm_s > 0.0 {
                    let s = feed_mm_s as f32;
                    speed_range[0] = speed_range[0].min(s);
                    speed_range[1] = speed_range[1].max(s);
                    if width > 0.0 && height > 0.0 {
                        let w = width as f32;
                        width_range[0] = width_range[0].min(w);
                        width_range[1] = width_range[1].max(w);
                        let flow = (speeds::bead_area_mm2(width, height) * feed_mm_s) as f32;
                        if flow.is_finite() && flow >= 0.0 {
                            flow_range[0] = flow_range[0].min(flow);
                            flow_range[1] = flow_range[1].max(flow);
                        }
                    }
                    if let Some(prev) = prev_pos
                        && layer != REPLAY_LIFECYCLE_LAYER
                    {
                        let len = (pos[0] - prev[0])
                            .hypot(pos[1] - prev[1])
                            .hypot(pos[2] - prev[2]);
                        layer_times[layer as usize] += len / feed_mm_s;
                    }
                }
            }
            if kind != 14 {
                prev_pos = Some(pos);
            }
            if kind == 14 {
                continue;
            }
            let points = i == 0 || matches!(kind, 11 | 12);
            let tool = if descriptor.info.tool_epoch_count > 0 {
                record_tool(&r)
            } else {
                0
            };
            *counts
                .entry((i / REPLAY_PAGE_EVENTS as usize, kind, tool, points))
                .or_default() += 1;
        }
        let mut layer_time_range = [f32::INFINITY, f32::NEG_INFINITY];
        for &t in &layer_times {
            if t > 0.0 && t.is_finite() {
                let tf = t as f32;
                layer_time_range[0] = layer_time_range[0].min(tf);
                layer_time_range[1] = layer_time_range[1].max(tf);
            }
        }
        let x_ray = XRayStatistics {
            speed_mm_s: speed_range,
            flow_mm3_s: flow_range,
            layer_time_s: layer_time_range,
            width_mm: width_range,
        };
        let mut groups: BTreeMap<_, _> = counts
            .into_iter()
            .map(|((page, kind, tool, points), count)| {
                (
                    (page, kind, tool, points),
                    Batch {
                        kind,
                        tool,
                        points,
                        seam: false,
                        instances: Arc::new(table::Table::with_capacity(if retain {
                            count
                        } else {
                            0
                        })),
                        events: Arc::new(Vec::with_capacity(count)),
                    },
                )
            })
            .collect();
        for i in 0..count {
            let r = record(i)?;
            let kind = r[46];
            // The first endpoint is an unknown-start marker only in the single-tool stream.
            if kind == 14 || (i == 0 && descriptor.info.tool_epoch_count > 0) {
                continue;
            }
            let marker = i == 0;
            let points = marker || matches!(kind, 11 | 12);
            let tool = if descriptor.info.tool_epoch_count > 0 {
                record_tool(&r)
            } else {
                0
            };
            let batch = groups
                .entry((i / REPLAY_PAGE_EVENTS as usize, kind, tool, points))
                .or_insert_with(|| Batch {
                    kind,
                    tool,
                    points,
                    seam: false,
                    instances: Arc::new(table::Table::with_capacity(0)),
                    events: Arc::new(vec![]),
                });
            let width_f64 = f64::from_le_bytes(r[48..56].try_into().unwrap());
            let height_f64 = f64::from_le_bytes(r[64..72].try_into().unwrap())
                - f64::from_le_bytes(r[56..64].try_into().unwrap());
            let feed_mm_s = f64::from_le_bytes(r[32..40].try_into().unwrap()) / 60.0;
            let rec_layer = record_layer(&r);
            let speed_b = quantize_xray_bucket(feed_mm_s as f32, x_ray.speed_mm_s);
            let flow_b = if width_f64 > 0.0 && height_f64 > 0.0 {
                quantize_xray_bucket(
                    (speeds::bead_area_mm2(width_f64, height_f64) * feed_mm_s) as f32,
                    x_ray.flow_mm3_s,
                )
            } else {
                0
            };
            let lt_b = if rec_layer != REPLAY_LIFECYCLE_LAYER {
                quantize_xray_bucket(layer_times[rec_layer as usize] as f32, x_ray.layer_time_s)
            } else {
                0
            };
            let width_b = quantize_xray_bucket(width_f64 as f32, x_ray.width_mm);
            let packed_class = u32::from(kind)
                | ((facets & 0xFF) << 4)
                | ((speed_b & 0xF) << 12)
                | ((flow_b & 0xF) << 16)
                | ((lt_b & 0xF) << 20)
                | ((width_b & 0xF) << 24);
            Arc::get_mut(&mut batch.instances)
                .unwrap()
                .push(beads::Instance {
                    start: if points { point(i)? } else { point(i - 1)? },
                    end: point(i)?,
                    width: width_f64 as f32,
                    height: height_f64 as f32,
                    class: packed_class,
                });
            Arc::get_mut(&mut batch.events)
                .unwrap()
                .push((i as u32, record_layer(&r)));
            if !retain && ((i + 1).is_multiple_of(REPLAY_PAGE_EVENTS as usize) || i + 1 == count) {
                let page = i / REPLAY_PAGE_EVENTS as usize;
                for (_, batch) in
                    groups.range_mut((page, 0, 0, false)..=(page, u8::MAX, u32::MAX, true))
                {
                    Arc::get_mut(&mut batch.instances)
                        .unwrap()
                        .spool(backing.as_ref().unwrap())?;
                }
            }
        }
        if !retain {
            for batch in groups.values_mut() {
                Arc::get_mut(&mut batch.instances)
                    .unwrap()
                    .spool(backing.as_ref().unwrap())?;
            }
        }
        let mut batches: Vec<_> = groups.into_values().collect();
        let mut seams = Vec::with_capacity(seam_count);
        let mut markers: BTreeMap<_, _> = seam_counts
            .into_iter()
            .map(|((page, kind, tool), count)| {
                (
                    (page, kind, tool),
                    Batch {
                        kind,
                        tool,
                        points: true,
                        seam: true,
                        instances: Arc::new(table::Table::with_capacity(if retain {
                            count
                        } else {
                            0
                        })),
                        events: Arc::new(Vec::with_capacity(count)),
                    },
                )
            })
            .collect();
        seams::scan_records(&records, |start| {
            let batch = markers
                .get_mut(&(
                    start.first_event as usize / REPLAY_PAGE_EVENTS as usize,
                    start.role,
                    start.tool,
                ))
                .unwrap();
            let position = (DVec3::from_array(start.position) - origin)
                .as_vec3()
                .to_array();
            Arc::get_mut(&mut batch.instances)
                .unwrap()
                .push(beads::Instance {
                    start: position,
                    end: position,
                    width: 0.0,
                    height: 0.0,
                    class: u32::from(start.role),
                });
            Arc::get_mut(&mut batch.events)
                .unwrap()
                .push((start.first_event, start.layer));
            seams.push(start);
        })?;
        batches.extend(markers.into_values());
        if !retain {
            for batch in &mut batches {
                Arc::get_mut(&mut batch.instances)
                    .unwrap()
                    .spool(backing.as_ref().unwrap())?;
            }
        }
        let beads = envelope.map(|mut beads| {
            for batch in &batches {
                if !batch.points && !batch.seam && matches!(batch.kind,1..=5|8..=10|13|15) {
                    beads.batches.push(beads::BeadBatch {
                        kind: batch.kind,
                        tool: batch.tool,
                        instances: batch.instances.clone(),
                        events: batch.events.clone(),
                    });
                }
            }
            beads
        });
        let owned_bytes = METADATA_BYTES
            + source.retained_bytes()
            + seams.capacity() * std::mem::size_of::<seams::SeamStart>()
            + batches
                .iter()
                .map(|b| {
                    b.instances.retained_bytes() + b.instances.len() * 36 + b.events.capacity() * 8
                })
                .sum::<usize>();
        if std::env::var_os("SPILING_OPEN_TRACE").as_deref() == Some(std::ffi::OsStr::new("1")) {
            let gpu_bytes = batches
                .iter()
                .map(|b| b.instances.len() * 36)
                .sum::<usize>();
            eprintln!(
                "SPILING_REPLAY {}",
                serde_json::json!({
                    "events": count, "raw_bytes": source.len(), "cpu_retained_bytes": owned_bytes - gpu_bytes,
                    "gpu_bytes": gpu_bytes, "batches": batches.len(), "resident_tables": retain,
                })
            );
        }
        Ok(Self {
            beads,
            layer_windows,
            event_count: descriptor.info.event_count,
            origin,
            batches,
            seams,
            owned_bytes,
            x_ray,
        })
    }
}

/// Catalog tints from captured evidence, never a local mixture/color predictor.
pub fn declared_tool_colors(workflow: &JobWorkflow) -> Option<[[f32; 4]; 2]> {
    let JobWorkflow::FixedDualMarlin { job } = workflow else {
        return None;
    };
    let mut colors = [None, None];
    for construction in &job.surface_constructions {
        for capture in construction
            .optical_origin
            .iter()
            .flat_map(|origin| &origin.materials)
        {
            let tool = job
                .tools
                .iter()
                .position(|tool| tool.material.id == capture.loaded_material.id)?;
            let spiling_contracts::appearance::AppearanceEvidence::CatalogEstimate { srgb } =
                capture.evidence.evidence
            else {
                continue;
            };
            let color = [srgb[0] as f32, srgb[1] as f32, srgb[2] as f32, 1.0];
            if colors[tool].is_some_and(|old| old != color) {
                return None;
            }
            colors[tool] = Some(color);
        }
    }
    Some([colors[0]?, colors[1]?])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn actual_golden_epochs_endpoints_ranges_and_budget() {
        for name in [
            "replay",
            "replay-sparse",
            "replay-fixed-dual",
            "replay-waste-only",
        ] {
            let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join(format!("../../fixtures/protocol/{name}.json"));
            let fixture: serde_json::Value =
                serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            let hex = fixture["data"].as_str().unwrap();
            let bytes: Vec<u8> = hex
                .as_bytes()
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u8::from_str_radix(std::str::from_utf8(c).unwrap(), 16).unwrap())
                .collect();
            let descriptor: ReplayDisplayDescriptor =
                serde_json::from_value(fixture["descriptor"].clone()).unwrap();
            let origin = DVec3::splat(0.125);
            let replay = Replay::project(&bytes, &descriptor, origin).unwrap();
            let all = View {
                pressure: true,
                seams: true,
                ..Default::default()
            };
            for batch in &replay.batches {
                assert_ne!(batch.kind, 14);
                if matches!(batch.kind, 11 | 12) {
                    assert!(batch.range(View::default()).is_empty());
                }
                assert_eq!(batch.range(all).len(), batch.instances.len());
                for (j, (event, layer)) in batch.events.iter().enumerate() {
                    let n = if batch.points { 1 } else { 2 };
                    for k in 0..n {
                        let actual = if batch.seam {
                            event - 1
                        } else if batch.points {
                            *event
                        } else {
                            event - 1 + k as u32
                        };
                        let expected = &fixture["actual_positions"][actual as usize];
                        let p = DVec3::new(
                            expected[0].as_f64().unwrap(),
                            expected[1].as_f64().unwrap(),
                            expected[2].as_f64().unwrap(),
                        ) - origin;
                        assert!(
                            (DVec3::from_array(
                                (if k == 0 {
                                    batch.instances.load().unwrap()[j].start
                                } else {
                                    batch.instances.load().unwrap()[j].end
                                })
                                .map(f64::from)
                            ) - p)
                                .length()
                                <= 0.001
                        );
                    }
                    if *layer == REPLAY_LIFECYCLE_LAYER {
                        assert!(
                            batch
                                .range(View {
                                    layer: Some(0),
                                    ..all
                                })
                                .is_empty()
                        );
                    }
                }
                assert!(batch.range(View { events: 0, ..all }).is_empty());
                if matches!(batch.kind, 0 | 6) {
                    assert!(
                        batch
                            .range(View {
                                travels: false,
                                ..all
                            })
                            .is_empty()
                    );
                }
                if batch.kind == 15 {
                    assert!(
                        !batch
                            .range(View {
                                travels: false,
                                ..all
                            })
                            .is_empty()
                    );
                }
            }
            assert!(replay.owned_bytes >= bytes.len());
        }
    }
}

#[cfg(test)]
mod bead_tests {
    use super::*;
    pub(super) fn fixture(name: &str) -> (Vec<u8>, ReplayDisplayDescriptor) {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../../fixtures/protocol/{name}.json"));
        let fixture: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let bytes = fixture["data"]
            .as_str()
            .unwrap()
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u8::from_str_radix(std::str::from_utf8(c).unwrap(), 16).unwrap())
            .collect();
        (
            bytes,
            serde_json::from_value(fixture["descriptor"].clone()).unwrap(),
        )
    }
    #[test]
    fn start_marker_uses_first_selected_actual_deposition_not_travel_or_context() {
        for name in [
            "replay",
            "replay-sparse",
            "replay-fixed-dual",
            "replay-waste-only",
        ] {
            let (bytes, descriptor) = fixture(name);
            let origin = DVec3::splat(0.125);
            let replay = Replay::project(&bytes, &descriptor, origin).unwrap();
            let records = bytes[REPLAY_HEADER_BYTES..]
                .as_chunks::<REPLAY_RECORD_BYTES>()
                .0;
            for view in [
                View::default(),
                View {
                    layer: Some(0),
                    ..View::default()
                },
                View {
                    layer: Some(1),
                    ..View::default()
                },
                View {
                    role: Some(5),
                    ..View::default()
                },
                View {
                    tool: Some(0),
                    ..View::default()
                },
                View {
                    tool: Some(1),
                    ..View::default()
                },
                View {
                    events: descriptor.info.event_count / 2,
                    ..View::default()
                },
                View {
                    events: 0,
                    ..View::default()
                },
                View {
                    visible: false,
                    ..View::default()
                },
            ] {
                // Oracle is chronological decoded commands, independent of role-sorted GPU batches.
                let expected = records.iter().enumerate().find(|(event, record)| {
                    let layer = record_layer(&record[..]);
                    let tool = record_tool(&record[..]);
                    view.visible
                        && (*event as u32) < view.events
                        && matches!(record[46], 1..=5 | 8..=10 | 13 | 15)
                        && view.layer.is_none_or(|lo| {
                            layer >= lo && layer <= view.layer_end.unwrap_or(lo).max(lo)
                        })
                        && view.role.is_none_or(|role| role == record[46])
                        && view.tool.is_none_or(|selected| selected == tool)
                });
                let actual = replay.toolpath_start(view);
                assert_eq!(actual.is_some(), expected.is_some(), "{name}");
                if let (Some((batch, vertex)), Some((event, _))) = (actual, expected) {
                    let batch = &replay.batches[batch];
                    assert_eq!(batch.events[vertex as usize].0 as usize, event);
                    let previous = &records[event - 1];
                    let expected = DVec3::from_array(std::array::from_fn(|axis| {
                        f64::from_le_bytes(previous[axis * 8..axis * 8 + 8].try_into().unwrap())
                    })) - origin;
                    let position = DVec3::from_array(
                        batch.instances.load().unwrap()[vertex as usize]
                            .start
                            .map(f64::from),
                    );
                    assert!((position - expected).length() <= 0.001);
                }
            }
        }
    }
    #[test]
    fn nominal_envelopes_keep_actual_endpoints_intervals_roles_and_epochs() {
        for name in [
            "replay",
            "replay-sparse",
            "replay-fixed-dual",
            "replay-waste-only",
        ] {
            let (bytes, descriptor) = fixture(name);
            let origin = DVec3::splat(0.125);
            let replay = Replay::project(&bytes, &descriptor, origin).unwrap();
            let beads = replay.beads.as_ref().unwrap();
            assert!(beads.chord_error_mm <= 0.001);
            assert_eq!(
                beads.statistics(View::default()).unwrap().count,
                descriptor.info.deposition_count as usize
            );
            assert!(
                beads
                    .statistics(View {
                        events: 0,
                        ..View::default()
                    })
                    .is_none()
            );
            assert!(
                beads
                    .statistics(View {
                        role: Some(14),
                        ..View::default()
                    })
                    .is_none()
            );
            assert!(
                beads
                    .statistics(View {
                        tool: Some(2),
                        ..View::default()
                    })
                    .is_none()
            );
            let number = |record: &[u8], offset| {
                f64::from_le_bytes(record[offset..offset + 8].try_into().unwrap())
            };
            let records = bytes[REPLAY_HEADER_BYTES..]
                .as_chunks::<REPLAY_RECORD_BYTES>()
                .0;
            assert_eq!(
                beads.instance_count,
                records.iter().filter(|r| r[47] & 2 != 0).count()
            );
            for batch in &beads.batches {
                let line = replay
                    .batches
                    .iter()
                    .find(|line| {
                        !line.points
                            && !line.seam
                            && line.kind == batch.kind
                            && line.tool == batch.tool
                    })
                    .unwrap();
                assert!(Arc::ptr_eq(&line.instances, &batch.instances));
                assert!(Arc::ptr_eq(&line.events, &batch.events));

                assert!(!matches!(batch.kind, 0 | 6 | 7 | 11 | 12 | 14));
                for (instance, (event, layer)) in batch
                    .instances
                    .load()
                    .unwrap()
                    .iter()
                    .zip(batch.events.iter())
                {
                    let record = &records[*event as usize];
                    let prior = &records[*event as usize - 1];
                    for (p, r) in [(instance.start, prior), (instance.end, record)] {
                        let expected =
                            DVec3::new(number(r, 0), number(r, 8), number(r, 16)) - origin;
                        assert!((DVec3::from_array(p.map(f64::from)) - expected).length() <= 0.001);
                    }
                    assert!((f64::from(instance.width) - number(record, 48)).abs() < 0.000001);
                    assert!(
                        (f64::from(instance.height) - (number(record, 64) - number(record, 56)))
                            .abs()
                            < 0.000001
                    );
                    assert!(
                        (f64::from(instance.end[2]) - f64::from(instance.height) + origin.z
                            - number(record, 56))
                        .abs()
                            < 0.000001
                    );
                    let selected = View {
                        role: Some(batch.kind),
                        tool: Some(batch.tool),
                        layer: Some(*layer),
                        events: event + 1,
                        ..View::default()
                    };
                    assert!(!batch.range(selected).is_empty());
                    assert!(
                        batch
                            .range(View {
                                role: Some(14),
                                ..selected
                            })
                            .is_empty()
                    );
                    assert!(
                        batch
                            .range(View {
                                tool: Some(2),
                                ..selected
                            })
                            .is_empty()
                    );
                    assert!(
                        batch
                            .range(View {
                                events: 0,
                                ..selected
                            })
                            .is_empty()
                    );
                }
            }
        }
    }
    #[test]
    fn shared_beads_fit_the_line_budget_and_numerical_fallback_keeps_checked_lines() {
        let (bytes, descriptor) = fixture("replay");
        assert!(Replay::project(&bytes, &descriptor, DVec3::NAN).is_err());
        assert!(Replay::project(&bytes, &descriptor, DVec3::splat(f64::INFINITY)).is_err());
        let source = spiling_chunks::ChunkSource::from_slice(&bytes, u64::MAX).unwrap();
        let replay =
            Replay::project_document_with_budget(&source, &descriptor, DVec3::ZERO, 0).unwrap();
        assert!(replay.beads.is_ok());
        assert!(!replay.batches.is_empty());
        for batch in &replay.batches {
            assert_eq!(batch.instances.capacity(), 0);
        }
        let replay = Replay::project(&bytes, &descriptor, DVec3::new(10_000.0, 0.0, 0.0)).unwrap();
        assert!(replay.beads.as_ref().unwrap_err().contains("numerical"));
        assert!(!replay.batches.is_empty());
    }
}

#[cfg(test)]
mod layer_range_tests {
    use super::*;
    #[test]
    fn other_layers_are_deposition_context_not_selected_playback_or_lifecycle() {
        let batch = Batch {
            kind: 1,
            tool: 0,
            points: false,
            seam: false,
            instances: Arc::new(table::Table::with_capacity(0)),
            events: Arc::new(vec![
                (0, REPLAY_LIFECYCLE_LAYER),
                (2, 0),
                (5, 1),
                (7, 1),
                (9, 2),
                (12, 3),
                (20, REPLAY_LIFECYCLE_LAYER),
            ]),
        };
        let view = View {
            layer: Some(1),
            events: 0,
            ..View::default()
        };
        // Below and above remain whole even at zero selected-command progress.
        // No selected paths or unattributed lifecycle sentinels enter context.
        assert_eq!(batch.context_ranges(view), [1..2, 4..6]);
        assert!(batch.range(view).is_empty());
        assert_eq!(
            batch.context_ranges(View {
                layer_end: Some(2),
                ..view
            }),
            [1..2, 5..6]
        );
        assert_eq!(
            batch.context_ranges(View {
                layer: Some(0),
                ..view
            }),
            [0..0, 2..6]
        );
        assert_eq!(
            batch.context_ranges(View {
                layer: Some(REPLAY_LIFECYCLE_LAYER - 1),
                ..view
            }),
            [1..6, 0..0]
        );
        for excluded in [
            View {
                context: false,
                ..view
            },
            View {
                layer: None,
                ..view
            },
            View {
                visible: false,
                ..view
            },
            View {
                role: Some(2),
                ..view
            },
            View {
                tool: Some(1),
                ..view
            },
        ] {
            assert!(batch.context_ranges(excluded).iter().all(Range::is_empty));
        }
        for kind in [0, 6, 7, 11, 12, 14] {
            let non_deposition = Batch {
                kind,
                events: batch.events.clone(),
                instances: Arc::new(table::Table::with_capacity(0)),
                points: false,
                seam: false,
                tool: 0,
            };
            assert!(
                non_deposition
                    .context_ranges(view)
                    .iter()
                    .all(Range::is_empty)
            );
        }
    }
    #[test]
    fn inclusive_layer_ranges_compose_with_exclusive_progress_and_role_tool_filters() {
        let events = [(2, 0), (3, 0), (5, 1), (7, 1), (9, 2), (12, 3)];
        let view = View {
            layer: Some(1),
            layer_end: Some(2),
            events: 9,
            ..Default::default()
        };
        assert_eq!(event_range(&events, 1, 0, view, 2), 4..8);
        let lifecycle = [
            (0, REPLAY_LIFECYCLE_LAYER),
            (2, 0),
            (5, 1),
            (7, 1),
            (9, 2),
            (20, REPLAY_LIFECYCLE_LAYER),
        ];
        assert_eq!(event_range(&lifecycle, 1, 0, view, 2), 4..8);
        assert_eq!(
            event_range(&lifecycle, 1, 0, View { events: 10, ..view }, 2),
            4..10
        );
        assert_eq!(
            event_range(&[(0, REPLAY_LIFECYCLE_LAYER)], 1, 0, view, 2),
            2..2
        );
        assert_eq!(
            event_range(&events, 1, 0, View { events: 10, ..view }, 1),
            2..5
        );
        assert_eq!(
            event_range(&events, 1, 0, View { events: 3, ..view }, 2),
            4..4
        );
        assert_eq!(
            event_range(
                &events,
                1,
                0,
                View {
                    role: Some(2),
                    ..view
                },
                2
            ),
            0..0
        );
        assert_eq!(
            event_range(
                &events,
                1,
                0,
                View {
                    tool: Some(1),
                    ..view
                },
                2
            ),
            0..0
        );
        assert_eq!(
            event_range(
                &events,
                1,
                0,
                View {
                    visible: false,
                    ..view
                },
                2
            ),
            0..0
        );
    }

    #[test]
    fn xray_quantization_and_channel_ranges() {
        assert_eq!(ColorMode::Role.shift(), 0);
        assert_eq!(ColorMode::Speed.shift(), 12);
        assert_eq!(ColorMode::Flow.shift(), 16);
        assert_eq!(ColorMode::LayerTime.shift(), 20);
        assert_eq!(ColorMode::Width.shift(), 24);
        assert_eq!(quantize_xray_bucket(10.0, [10.0, 100.0]), 0);
        assert_eq!(quantize_xray_bucket(100.0, [10.0, 100.0]), 15);
        assert_eq!(quantize_xray_bucket(55.0, [10.0, 100.0]), 8);
        assert_eq!(quantize_xray_bucket(42.0, [42.0, 42.0]), 7);
        let stats = XRayStatistics {
            speed_mm_s: [20.0, 200.0],
            flow_mm3_s: [1.5, 14.0],
            layer_time_s: [2.0, 12.0],
            width_mm: [0.4, 0.45],
        };
        assert_eq!(stats.range(ColorMode::Role), None);
        assert_eq!(stats.range(ColorMode::Speed), Some([20.0, 200.0]));
        assert_eq!(stats.range(ColorMode::Flow), Some([1.5, 14.0]));
        assert_eq!(stats.range(ColorMode::LayerTime), Some([2.0, 12.0]));
        assert_eq!(stats.range(ColorMode::Width), Some([0.4, 0.45]));
    }
}
