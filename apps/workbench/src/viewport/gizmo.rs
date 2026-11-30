// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

//! Interactive bed-plane transform gizmo (XY move + constrained X/Y arrows +
//! Z-rotate ring) for the selected source occurrence.
//!
//! Drag gestures preview locally by updating the occurrence's GPU instance pose
//! without issuing engine edits mid-drag, then emit one committed [`RigidPoseMm`]
//! on pointer release so Undo/Redo stays atomic.

use crate::scene::Scene;
use glam::{DMat4, DQuat, DVec3};
use spiling_contracts::geometry::{OccurrenceId, RigidPoseMm};

pub struct Canvas {
    pub occurrence_id: OccurrenceId,
    pub committed: Option<RigidPoseMm>,
}

impl Canvas {
    pub fn new(occurrence_id: OccurrenceId) -> Self {
        Self {
            occurrence_id,
            committed: None,
        }
    }
}

pub struct Projection {
    pub matrix: DMat4,
    pub center: DVec3,
    pub rect: egui::Rect,
}

impl Projection {
    fn project(&self, world_mm: DVec3) -> egui::Pos2 {
        let clip = self.matrix.project_point3(world_mm - self.center);
        self.rect.center()
            + egui::vec2(
                clip.x as f32 * self.rect.width() * 0.5,
                -clip.y as f32 * self.rect.height() * 0.5,
            )
    }

    fn hit_horizontal_plane(&self, pointer: egui::Pos2, z_mm: f64) -> Option<DVec3> {
        ray_hit_z_plane(self.matrix, self.center, self.rect, pointer, z_mm)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    MoveXY,
    MoveX,
    MoveY,
    RotateZ,
}

#[derive(Clone, Copy, Debug)]
struct ActiveDrag {
    occurrence_id: OccurrenceId,
    mode: Mode,
    original_pose: RigidPoseMm,
    pivot_world_mm: DVec3,
    start_hit_mm: DVec3,
    start_angle_rad: f64,
    current_pose: RigidPoseMm,
    delta_xy_mm: [f64; 2],
    delta_deg: f64,
}

#[derive(Default)]
pub struct Interaction {
    drag: Option<ActiveDrag>,
}

impl Interaction {
    pub fn clear(&mut self) {
        self.drag = None;
    }

    pub fn preview_pose(&self) -> Option<(OccurrenceId, RigidPoseMm)> {
        self.drag.map(|d| (d.occurrence_id, d.current_pose))
    }

    /// Process gizmo pointer interaction and paint the 3D overlay.
    /// Returns `true` when the gizmo owns the pointer (suppressing camera orbit/pick).
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        projection: &Projection,
        scene: &Scene,
        canvas: &mut Canvas,
        allow_pointer: bool,
    ) -> bool {
        let Some(occurrence) = scene
            .occurrences
            .iter()
            .find(|o| o.occurrence_id == canvas.occurrence_id)
        else {
            self.drag = None;
            return false;
        };
        if self
            .drag
            .is_some_and(|d| d.occurrence_id != occurrence.occurrence_id)
        {
            self.drag = None;
        }
        let Some(bounds) = scene.occurrence_bounds(occurrence) else {
            self.drag = None;
            return false;
        };

        // Visual anchor: pivot at world XY center on the occurrence's bottom Z plane.
        let base_pivot = DVec3::new(
            (bounds.min[0] + bounds.max[0]) * 0.5,
            (bounds.min[1] + bounds.max[1]) * 0.5,
            bounds.min[2],
        );
        let live_pivot = self.drag.map_or(base_pivot, |d| {
            DVec3::new(
                d.pivot_world_mm.x + d.delta_xy_mm[0],
                d.pivot_world_mm.y + d.delta_xy_mm[1],
                d.pivot_world_mm.z,
            )
        });
        let span_xy = (bounds.max[0] - bounds.min[0]).hypot(bounds.max[1] - bounds.min[1]);
        let arm_mm = (span_xy * 0.45).clamp(16.0, 90.0);
        let ring_r_mm = (span_xy * 0.58).clamp(22.0, 120.0);
        let yaw_rad = self.drag.map_or(0.0, |d| d.delta_deg.to_radians());

        let origin_px = projection.project(live_pivot);
        let x_tip_px = projection.project(live_pivot + DVec3::new(arm_mm, 0.0, 0.0));
        let y_tip_px = projection.project(live_pivot + DVec3::new(0.0, arm_mm, 0.0));
        let rot_world = live_pivot
            + DVec3::new(
                ring_r_mm * (std::f64::consts::FRAC_PI_4 + yaw_rad).cos(),
                ring_r_mm * (std::f64::consts::FRAC_PI_4 + yaw_rad).sin(),
                0.0,
            );
        let rot_px = projection.project(rot_world);

        let sense = if allow_pointer {
            egui::Sense::drag()
        } else {
            egui::Sense::hover()
        };
        let handle_specs = [
            (
                "bed-gizmo-xy",
                Mode::MoveXY,
                origin_px,
                24.0,
                "Drag on bed to move XY (hold Shift for 1 mm snap)",
            ),
            (
                "bed-gizmo-x",
                Mode::MoveX,
                x_tip_px,
                22.0,
                "Drag along X axis (hold Shift for 1 mm snap)",
            ),
            (
                "bed-gizmo-y",
                Mode::MoveY,
                y_tip_px,
                22.0,
                "Drag along Y axis (hold Shift for 1 mm snap)",
            ),
            (
                "bed-gizmo-rot",
                Mode::RotateZ,
                rot_px,
                24.0,
                "Drag around part to rotate Z (hold Shift for 15° snap)",
            ),
        ];

        let mut owns_pointer = self.drag.is_some();
        let shift = ui.input(|i| i.modifiers.shift);
        let mut hovered_mode = None;

        for (id_salt, mode, pos, size, tip) in handle_specs {
            if !pos.is_finite() || !projection.rect.expand(24.0).contains(pos) {
                continue;
            }
            let r = ui
                .interact(
                    egui::Rect::from_center_size(pos, egui::vec2(size, size)),
                    ui.scope_id()
                        .with(id_salt)
                        .with(occurrence.occurrence_id.get()),
                    sense,
                )
                .on_hover_text(tip);
            if r.hovered() {
                hovered_mode = Some(mode);
            }
            if r.drag_started()
                && let Some(pointer) = ui.input(|i| i.pointer.interact_pos())
                && let Some(hit) = projection.hit_horizontal_plane(pointer, base_pivot.z)
            {
                let start_angle_rad = (hit.y - base_pivot.y).atan2(hit.x - base_pivot.x);
                self.drag = Some(ActiveDrag {
                    occurrence_id: occurrence.occurrence_id,
                    mode,
                    original_pose: occurrence.pose,
                    pivot_world_mm: base_pivot,
                    start_hit_mm: hit,
                    start_angle_rad,
                    current_pose: occurrence.pose,
                    delta_xy_mm: [0.0, 0.0],
                    delta_deg: 0.0,
                });
                owns_pointer = true;
            }
            if r.dragged()
                && let Some(active) = &mut self.drag
                && active.mode == mode
                && let Some(pointer) = ui.input(|i| i.pointer.interact_pos())
                && let Some(hit) = projection.hit_horizontal_plane(pointer, active.pivot_world_mm.z)
            {
                match mode {
                    Mode::MoveXY | Mode::MoveX | Mode::MoveY => {
                        let raw_dx = if mode == Mode::MoveY {
                            0.0
                        } else {
                            hit.x - active.start_hit_mm.x
                        };
                        let raw_dy = if mode == Mode::MoveX {
                            0.0
                        } else {
                            hit.y - active.start_hit_mm.y
                        };
                        let (pose, dx, dy) =
                            apply_xy_drag(active.original_pose, raw_dx, raw_dy, shift);
                        active.current_pose = pose;
                        active.delta_xy_mm = [dx, dy];
                    }
                    Mode::RotateZ => {
                        let angle = (hit.y - active.pivot_world_mm.y)
                            .atan2(hit.x - active.pivot_world_mm.x);
                        let raw_deg = (angle - active.start_angle_rad).to_degrees();
                        let (pose, deg) = apply_z_rotate(
                            active.original_pose,
                            active.pivot_world_mm,
                            raw_deg,
                            shift,
                        );
                        active.current_pose = pose;
                        active.delta_deg = deg;
                    }
                }
                owns_pointer = true;
                ui.ctx().request_repaint();
            }
            if r.drag_stopped()
                && let Some(active) = self.drag.take()
            {
                if active.current_pose != active.original_pose
                    && active.current_pose.validate().is_ok()
                {
                    canvas.committed = Some(active.current_pose);
                }
                owns_pointer = true;
            }
            if r.hovered()
                || ui.input(|i| {
                    i.pointer
                        .press_origin()
                        .is_some_and(|origin| origin.distance(pos) < size * 0.6)
                })
            {
                owns_pointer = true;
            }
        }

        // Paint the crisp 3D gizmo overlay (X/Y arrows, center XY disc, Z-rotate ring).
        let painter = ui.painter().with_clip_rect(projection.rect);
        let dark = ui.visuals().dark_mode;
        let x_color = egui::Color32::from_rgb(220, 76, 68);
        let y_color = egui::Color32::from_rgb(76, 175, 80);
        let z_color = egui::Color32::from_rgb(66, 153, 225);
        let center_fill = if dark {
            egui::Color32::from_rgba_unmultiplied(240, 244, 248, 220)
        } else {
            egui::Color32::from_rgba_unmultiplied(32, 40, 52, 220)
        };
        let active_mode = self.drag.map(|d| d.mode).or(hovered_mode);

        // Z-rotation ring around live_pivot.
        const SEGMENTS: usize = 48;
        let mut ring_pts = Vec::with_capacity(SEGMENTS + 1);
        for i in 0..=SEGMENTS {
            let theta = std::f64::consts::TAU * (i as f64 / SEGMENTS as f64);
            let p = projection.project(
                live_pivot + DVec3::new(ring_r_mm * theta.cos(), ring_r_mm * theta.sin(), 0.0),
            );
            if p.is_finite() {
                ring_pts.push(p);
            }
        }
        if ring_pts.len() >= 2 {
            let ring_stroke = egui::Stroke::new(
                if active_mode == Some(Mode::RotateZ) {
                    2.5
                } else {
                    1.5
                },
                z_color.gamma_multiply(if active_mode == Some(Mode::RotateZ) {
                    1.0
                } else {
                    0.65
                }),
            );
            painter.add(egui::Shape::line(ring_pts, ring_stroke));
        }

        // X and Y move arrows.
        if origin_px.is_finite() && x_tip_px.is_finite() {
            let w = if active_mode == Some(Mode::MoveX) {
                3.0
            } else {
                2.0
            };
            painter.line_segment([origin_px, x_tip_px], egui::Stroke::new(w, x_color));
            painter.circle_filled(
                x_tip_px,
                if active_mode == Some(Mode::MoveX) {
                    6.5
                } else {
                    5.0
                },
                x_color,
            );
        }
        if origin_px.is_finite() && y_tip_px.is_finite() {
            let w = if active_mode == Some(Mode::MoveY) {
                3.0
            } else {
                2.0
            };
            painter.line_segment([origin_px, y_tip_px], egui::Stroke::new(w, y_color));
            painter.circle_filled(
                y_tip_px,
                if active_mode == Some(Mode::MoveY) {
                    6.5
                } else {
                    5.0
                },
                y_color,
            );
        }
        // Z-rotation knob.
        if rot_px.is_finite() {
            let r = if active_mode == Some(Mode::RotateZ) {
                7.5
            } else {
                6.0
            };
            painter.circle_filled(rot_px, r, z_color);
            painter.circle_stroke(rot_px, r + 1.0, egui::Stroke::new(1.5, center_fill));
        }
        // Center XY move disc.
        if origin_px.is_finite() {
            let r = if active_mode == Some(Mode::MoveXY) {
                8.0
            } else {
                6.5
            };
            painter.circle_filled(origin_px, r, center_fill);
            painter.circle_stroke(
                origin_px,
                r,
                egui::Stroke::new(1.5, ui.visuals().selection.stroke.color),
            );
        }

        // Live drag HUD readout.
        if let Some(active) = self.drag {
            let label = match active.mode {
                Mode::MoveXY | Mode::MoveX | Mode::MoveY => format!(
                    "ΔX {:+.1} mm · ΔY {:+.1} mm{}",
                    active.delta_xy_mm[0],
                    active.delta_xy_mm[1],
                    if shift { " [1 mm snap]" } else { "" }
                ),
                Mode::RotateZ => format!(
                    "ΔZ {:+.1}°{}",
                    active.delta_deg,
                    if shift { " [15° snap]" } else { "" }
                ),
            };
            let anchor = match active.mode {
                Mode::RotateZ => rot_px,
                Mode::MoveX => x_tip_px,
                Mode::MoveY => y_tip_px,
                Mode::MoveXY => origin_px,
            };
            if anchor.is_finite() {
                painter.text(
                    anchor + egui::vec2(14.0, -14.0),
                    egui::Align2::LEFT_BOTTOM,
                    label,
                    egui::FontId::proportional(12.5),
                    ui.visuals().text_color(),
                );
            }
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
        } else if hovered_mode.is_some() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
        }

        owns_pointer
    }
}

/// Intersect the pointer's screen ray with the horizontal plane `z = z_mm` in world mm.
pub(crate) fn ray_hit_z_plane(
    matrix: DMat4,
    center: DVec3,
    rect: egui::Rect,
    pointer: egui::Pos2,
    z_mm: f64,
) -> Option<DVec3> {
    if rect.width() <= 0.0 || rect.height() <= 0.0 {
        return None;
    }
    let ndc_x = 2.0 * f64::from((pointer.x - rect.left()) / rect.width()) - 1.0;
    let ndc_y = 1.0 - 2.0 * f64::from((pointer.y - rect.top()) / rect.height());
    let inverse = matrix.inverse();
    let near = center + inverse.project_point3(DVec3::new(ndc_x, ndc_y, 0.0));
    let far = center + inverse.project_point3(DVec3::new(ndc_x, ndc_y, 1.0));
    let dir = far - near;
    if dir.z.abs() < 1e-6 {
        return None;
    }
    let t = (z_mm - near.z) / dir.z;
    if !t.is_finite() {
        return None;
    }
    let hit = near + dir * t;
    hit.is_finite().then_some(hit)
}

/// Compute an updated XY-translated pose, snapping to 1 mm increments when `snap == true`.
pub(crate) fn apply_xy_drag(
    original: RigidPoseMm,
    raw_dx: f64,
    raw_dy: f64,
    snap: bool,
) -> (RigidPoseMm, f64, f64) {
    let quantize = |v: f64| {
        if snap {
            v.round()
        } else {
            (v * 10.0).round() * 0.1
        }
    };
    let dx = quantize(raw_dx);
    let dy = quantize(raw_dy);
    let pose = RigidPoseMm {
        translation_mm: [
            original.translation_mm[0] + dx,
            original.translation_mm[1] + dy,
            original.translation_mm[2],
        ],
        rotation_xyzw: original.rotation_xyzw,
    };
    (pose, dx, dy)
}

/// Compute an updated pose rotated around the world +Z axis passing through `pivot_world_mm`,
/// snapping to 15° increments when `snap == true`.
pub(crate) fn apply_z_rotate(
    original: RigidPoseMm,
    pivot_world_mm: DVec3,
    raw_deg: f64,
    snap: bool,
) -> (RigidPoseMm, f64) {
    let mut deg = ((raw_deg + 180.0).rem_euclid(360.0)) - 180.0;
    deg = if snap {
        (deg / 15.0).round() * 15.0
    } else {
        (deg * 2.0).round() * 0.5
    };
    let q_delta = DQuat::from_rotation_z(deg.to_radians());
    let q_orig = DQuat::from_array(original.rotation_xyzw);
    let q_new = (q_delta * q_orig).normalize();
    let t_orig = DVec3::from_array(original.translation_mm);
    let pivot_xy = DVec3::new(pivot_world_mm.x, pivot_world_mm.y, t_orig.z);
    let t_new = pivot_xy + q_delta * (t_orig - pivot_xy);
    let pose = RigidPoseMm {
        translation_mm: [t_new.x, t_new.y, t_orig.z],
        rotation_xyzw: q_new.to_array(),
    };
    (pose, deg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xy_drag_translates_and_snaps_to_1mm() {
        let orig = RigidPoseMm {
            translation_mm: [10.0, 20.0, 0.0],
            rotation_xyzw: [0.0, 0.0, 0.0, 1.0],
        };
        let (free, dx, dy) = apply_xy_drag(orig, 3.44, -1.26, false);
        assert!((dx - 3.4).abs() < 1e-9);
        assert!((dy - (-1.3)).abs() < 1e-9);
        assert!((free.translation_mm[0] - 13.4).abs() < 1e-9);
        assert!((free.translation_mm[1] - 18.7).abs() < 1e-9);

        let (snapped, sdx, sdy) = apply_xy_drag(orig, 3.6, -1.2, true);
        assert_eq!(sdx, 4.0);
        assert_eq!(sdy, -1.0);
        assert_eq!(snapped.translation_mm, [14.0, 19.0, 0.0]);
    }

    #[test]
    fn z_rotate_pivots_around_world_center_and_snaps_to_15_deg() {
        let orig = RigidPoseMm {
            translation_mm: [10.0, 10.0, 0.0],
            rotation_xyzw: [0.0, 0.0, 0.0, 1.0],
        };
        // Pivot at part center (20, 10, 0); rotating +90° around (20, 10) moves origin (10, 10) to (20, 0).
        let pivot = DVec3::new(20.0, 10.0, 0.0);
        let (rot, deg) = apply_z_rotate(orig, pivot, 88.0, true);
        assert_eq!(deg, 90.0);
        assert!((rot.translation_mm[0] - 20.0).abs() < 1e-6);
        assert!((rot.translation_mm[1] - 0.0).abs() < 1e-6);
        assert_eq!(rot.translation_mm[2], 0.0);
        assert!(rot.validate().is_ok());
    }

    #[test]
    fn ray_hit_z_plane_recovers_exact_bed_coordinates() {
        // Simple orthographic top-down matrix mapping world [-100..100] -> NDC [-1..1].
        let matrix = glam::DMat4::from_scale(glam::DVec3::new(0.01, 0.01, -0.002));
        let center = DVec3::new(50.0, 50.0, 0.0);
        let rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(200.0, 200.0));
        // Screen center (100, 100) maps to world `center` (50, 50, 0).
        let hit = ray_hit_z_plane(matrix, center, rect, egui::pos2(100.0, 100.0), 0.0).unwrap();
        assert!((hit.x - 50.0).abs() < 1e-6);
        assert!((hit.y - 50.0).abs() < 1e-6);
        assert!((hit.z - 0.0).abs() < 1e-6);
    }
}
