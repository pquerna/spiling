// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

use super::{Phase, Workbench, ui};
use spiling_contracts::geometry::*;

impl Workbench {
    pub(super) fn source_display_visible(&self) -> bool {
        if self.import_selection.is_some() && self.display_current() {
            return true;
        }
        let has_review = !self.layout.open
            && (self.work_area.workspace == super::Workspace::Review || self.analysis.open)
            && self.selected_manufacturing_review().is_some();
        let analysis = &self.analysis.view;
        if analysis.enabled
            && analysis.valid()
            && (!analysis.local_frame || self.analysis_pose().is_some())
            && (!analysis.selected_only || self.occurrence.is_some())
        {
            analysis.representation != crate::analysis::Representation::Actual
        } else {
            !has_review || self.manufacturing.replay.source
        }
    }
    pub(super) fn focus_selection(&mut self) {
        if !self.display_current() || !self.source_display_visible() {
            return;
        }
        if let Some(scene) = &self.state.display {
            match scene.focus_target(self.selected.as_ref(), self.occurrence) {
                Ok(target) => {
                    self.viewport.focus_on(scene, target);
                }
                Err(error) => {
                    self.local_problem = Some(error.into());
                }
            }
        }
    }
    pub(super) fn reveal_selection(&mut self) {
        if !self.display_current() || !self.source_display_visible() {
            return;
        }
        if let Some(scene) = &self.state.display {
            match scene.focus_target(self.selected.as_ref(), self.occurrence) {
                Ok(target) => {
                    self.viewport
                        .reveal_area(scene, target, &[self.occurrence.unwrap()]);
                }
                Err(error) => {
                    self.local_problem = Some(error.into());
                }
            }
        }
    }
    pub(super) fn clear_selection(&mut self) {
        if self.subject_drafts() {
            self.navigation = Some(super::navigation::Navigation::ClearSelection);
        } else {
            self.selected = None;
            self.occurrence = None;
            self.pose_revision = None;
        }
    }

    pub(super) fn display_current(&self) -> bool {
        self.state.phase == Phase::Running
            && self.state.display.as_ref().is_some_and(|d| {
                self.state
                    .scene
                    .as_ref()
                    .is_some_and(|s| d.same_revision(s))
            })
    }
    pub(super) fn select_face(&mut self, reference: FaceRef) {
        if self.selected.as_ref() != Some(&reference) && self.subject_drafts() {
            self.navigation = Some(super::navigation::Navigation::Face(reference));
            return;
        }
        if self.occurrence != Some(reference.occurrence_id) {
            self.pose_revision = None;
        }
        self.occurrence = Some(reference.occurrence_id);
        self.selected = Some(reference.clone());
        self.queued_geometry = Some(GeometryCommand::InspectFace { reference });
    }
    pub(super) fn tree_ui(&mut self, ui: &mut egui::Ui) {
        self.plates_ui(ui);
        ui::pane_header(ui, "Model", "");
        if self.analysis.view.enabled {
            ui.weak(format!(
                "Section {:?} · {:.3} mm",
                self.analysis.view.axis, self.analysis.view.offset_mm
            ));
        }

        let Some(scene) = self.state.display.clone() else {
            ui.weak("Waiting for native scene");
            return;
        };
        let current = self.display_current() && !self.state.busy;
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.add_enabled_ui(current, |ui| {
                for (index, occurrence) in scene.occurrences.iter().enumerate() {
                    let Some(definition) = scene.definition(&occurrence.definition_id) else {
                        continue;
                    };
                    let normalized = definition.record.provenance.normalized.as_ref();
                    let not_applied = normalized.map_or(0, |source| {
                        source
                            .findings
                            .iter()
                            .filter(|f| f.kind == ImportFindingKind::NotApplied)
                            .count()
                    });
                    let mut title = format!(
                        "{} · {}",
                        normalized.map_or(
                            definition.record.provenance.source_name.as_str(),
                            |source| source.object_name.as_str(),
                        ),
                        index + 1
                    );
                    if not_applied > 0 {
                        title.push_str(&format!(" · {not_applied} not applied"));
                    }
                    let title = egui::RichText::new(title);
                    let title = if not_applied > 0 {
                        title.color(ui::Tokens::for_ui(ui).warning)
                    } else {
                        title
                    };
                    let row = egui::CollapsingHeader::new(title)
                        .id_salt(occurrence.occurrence_id)
                        .default_open(scene.occurrences.len() == 1)
                        .show(ui, |ui| {
                            if let Some(source) = &definition.record.provenance.normalized {
                                self.import_details_ui(ui, &scene, occurrence, source);
                            }
                            if ui
                                .selectable_label(
                                    self.occurrence.as_ref() == Some(&occurrence.occurrence_id),
                                    "Properties",
                                )
                                .clicked()
                            {
                                self.choose_occurrence(occurrence.occurrence_id);
                            }
                            let writable = self
                                .state
                                .project
                                .as_ref()
                                .is_some_and(|p| !p.read_only);
                            if ui
                                .add_enabled(writable, egui::Button::new("Reload CAD…"))
                                .on_hover_text(
                                    "Reload this part from an updated STEP/STL/3MF revision and remap preserved BREP face rules",
                                )
                                .clicked()
                            {
                                self.queued_reload = Some(definition.record.definition_id.clone());
                            }
                            if let Some(preview) = self.state.reload_preview.clone()
                                && preview.definition_id == definition.record.definition_id
                            {
                                ui.group(|ui| {
                                    ui.strong("CAD reload preview");
                                    ui.label(format!(
                                        "{} preserved · {} confirm · {} removed",
                                        preview.diff.preserved_count,
                                        preview.diff.needs_confirm_count,
                                        preview.diff.removed_count,
                                    ));
                                    if let (Some(hello), Some(project)) =
                                        (self.state.hello.clone(), self.state.project.clone())
                                    {
                                        ui.horizontal(|ui| {
                                            if ui
                                                .add_enabled(
                                                    writable,
                                                    egui::Button::new("Apply reload"),
                                                )
                                                .clicked()
                                            {
                                                self.queued_geometry =
                                                    Some(GeometryCommand::ReloadDefinition {
                                                        session_id: hello.session_id.clone(),
                                                        base_revision: scene.summary.revision,
                                                        project_revision: project.revision,
                                                        definition_id: preview
                                                            .definition_id
                                                            .clone(),
                                                        source: preview.source.clone(),
                                                        options: ModelImportOptions::default(),
                                                        display: SourceDisplayDemand::Preview,
                                                        preview_only: false,
                                                        confirm_ambiguous: false,
                                                    });
                                            }
                                            if preview.diff.needs_confirm_count > 0
                                                && ui
                                                    .add_enabled(
                                                        writable,
                                                        egui::Button::new(
                                                            "Accept ambiguous & apply",
                                                        ),
                                                    )
                                                    .clicked()
                                            {
                                                self.queued_geometry =
                                                    Some(GeometryCommand::ReloadDefinition {
                                                        session_id: hello.session_id.clone(),
                                                        base_revision: scene.summary.revision,
                                                        project_revision: project.revision,
                                                        definition_id: preview
                                                            .definition_id
                                                            .clone(),
                                                        source: preview.source.clone(),
                                                        options: ModelImportOptions::default(),
                                                        display: SourceDisplayDemand::Preview,
                                                        preview_only: false,
                                                        confirm_ambiguous: true,
                                                    });
                                            }
                                            if ui.button("Cancel").clicked() {
                                                self.queued_host =
                                                    Some(crate::host::Command::ClearReloadPreview);
                                            }
                                        });
                                    }
                                });
                            }
                            if let DefinitionDisplay::Unavailable { error } =
                                &definition.record.display
                            {
                                ui.colored_label(
                                    ui::Tokens::for_ui(ui).warning,
                                    "Preview unavailable",
                                ).on_hover_text(format!("Source remains loaded; slicing is checked separately. {}", error.message));
                            } else if matches!(definition.record.display, DefinitionDisplay::NotRequested) {
                                ui.weak("Preview not requested");
                            }
                            if let Some(profile) = definition
                                .chunks
                                .first()
                                .map(|chunk| chunk.metadata.mesh_profile)
                                .filter(|&profile| {
                                    profile.surface_tolerance_mm()
                                        > MESH_SURFACE_TOLERANCE_MM
                                })
                            {
                                ui.colored_label(
                                    ui::Tokens::for_ui(ui).warning,
                                    format!(
                                        "Coarser display (±{} mm) to fit the scene display capacity; geometry and slicing are unchanged",
                                        profile.surface_tolerance_mm()
                                    ),
                                );
                            }
                            egui::CollapsingHeader::new(format!("Faces ({})", definition.faces.len()))
                                .id_salt(("faces", occurrence.occurrence_id))
                                .show(ui, |ui| {
                            egui::ScrollArea::vertical()
                                .id_salt(occurrence.occurrence_id)
                                .max_height(240.0)
                                .show_rows(ui, 24.0, definition.faces.len(), |ui, range| {
                                    for ordinal in range {
                                        let face = &definition.faces[ordinal];
                                        let selected = self.selected.as_ref().is_some_and(|r| {
                                            r.occurrence_id == occurrence.occurrence_id
                                                && r.face_id == face.face_id
                                        });
                                        let response = ui
                                            .selectable_label(
                                                selected,
                                                format!("Face {}", ordinal + 1),
                                            )
                                            .on_hover_text(
                                                "Select to inspect; double-click to focus",
                                            );
                                        if response.clicked()
                                            && let Some(reference) =
                                                scene.reference(occurrence, ordinal)
                                        {
                                            self.select_face(reference.clone());
                                            if response.double_clicked()
                                                && self.selected.as_ref() == Some(&reference)
                                            {
                                                self.focus_selection();
                                            }
                                        }
                                    }
                                });
                                });
                        });
                    if let (Some(p), Some(h)) = (&self.state.project, &self.state.hello) {
                        row.header_response
                            .interact(egui::Sense::click_and_drag())
                            .dnd_set_drag_payload(ui::PlatePartDrag {
                                project: p.project_id.clone(),
                                revision: p.revision,
                                session: h.session_id.clone(),
                                scene: scene.summary.revision,
                                source: p.layout_id.clone(),
                                part: occurrence.occurrence_id,
                            });
                    }
                }
            });
        });
    }
    pub(super) fn selection_ui(&mut self, ui: &mut egui::Ui) {
        let Some(scene) = self.state.display.clone() else {
            return;
        };
        let Some(occurrence) = scene
            .occurrences
            .iter()
            .find(|o| Some(&o.occurrence_id) == self.occurrence.as_ref())
        else {
            return;
        };
        let current = self.display_current() && !self.state.busy;
        ui::pane_header(ui, "Selection", "Source occurrence");
        if ui::close(ui, "Clear selection") {
            self.clear_selection();
            return;
        }
        self.button(ui, super::Action::FocusSelection);
        self.button(ui, super::Action::RevealSelection);
        if self.pose_revision != Some(scene.summary.revision) {
            self.pose[..3].copy_from_slice(&occurrence.pose.translation_mm);
            let (x, y, z) = glam::DQuat::from_array(occurrence.pose.rotation_xyzw)
                .to_euler(glam::EulerRot::XYZ);
            self.pose[3..].copy_from_slice(&[x.to_degrees(), y.to_degrees(), z.to_degrees()]);
            self.pose_original = self.pose;
            self.pose_revision = Some(scene.summary.revision);
        }
        ui.add_enabled_ui(
            current && self.state.project.as_ref().is_some_and(|p| !p.read_only),
            |ui| {
                ui.collapsing("Position and orientation", |ui| {
                    for (i, label) in [
                        "X (mm)",
                        "Y (mm)",
                        "Z (mm)",
                        "X rotation (°)",
                        "Y rotation (°)",
                        "Z rotation (°)",
                    ]
                    .iter()
                    .enumerate()
                    {
                        ui::number(ui, label, &mut self.pose[i], 0.1);
                    }
                    let rotation = glam::DQuat::from_euler(
                        glam::EulerRot::XYZ,
                        self.pose[3].to_radians(),
                        self.pose[4].to_radians(),
                        self.pose[5].to_radians(),
                    );
                    let pose = RigidPoseMm {
                        translation_mm: [self.pose[0], self.pose[1], self.pose[2]],
                        rotation_xyzw: rotation.to_array(),
                    };
                    let valid = pose.validate().is_ok();
                    if self.pose != self.pose_original
                        && ui::primary(
                            ui,
                            "Apply pose",
                            (!valid).then_some("Enter a finite position and rotation"),
                        )
                        && let Some(project) = &self.state.project
                    {
                        self.queued_geometry = Some(GeometryCommand::SetInstancePose {
                            session_id: scene.summary.session_id.clone(),
                            base_revision: scene.summary.revision,
                            project_revision: project.revision,
                            occurrence_id: occurrence.occurrence_id,
                            pose,
                        });
                    }
                    if ui
                        .add_enabled(valid, egui::Button::new("Add posed copy"))
                        .clicked()
                    {
                        self.queued_geometry = Some(GeometryCommand::AddInstance {
                            session_id: scene.summary.session_id.clone(),
                            base_revision: scene.summary.revision,
                            definition_id: occurrence.definition_id.clone(),
                            pose,
                        });
                    }
                    if ui.button("Remove occurrence").clicked() {
                        self.queued_geometry = Some(GeometryCommand::RemoveInstance {
                            session_id: scene.summary.session_id.clone(),
                            base_revision: scene.summary.revision,
                            occurrence_id: occurrence.occurrence_id,
                        });
                    }
                });
                if let (Some(project), Some(hello)) = (&self.state.project, &self.state.hello)
                    && let Some(intent_arc) = &self.state.manufacturing.intent
                    && matches!(
                        &intent_arc.printer.workflow,
                        spiling_contracts::manufacturing::JobWorkflow::CompleteMarlin { job }
                            if job.bambu_series().is_some()
                    )
                {
                    let (current_slot, slot_count) = match &intent_arc.printer.workflow {
                        spiling_contracts::manufacturing::JobWorkflow::CompleteMarlin { job } => {
                            if let Some(ams) = job.bambu_ams() {
                                (
                                    ams.slot_for_occurrence(occurrence.occurrence_id),
                                    ams.slots.len().clamp(4, 16),
                                )
                            } else {
                                (0u8, 4usize)
                            }
                        }
                        _ => (0u8, 4usize),
                    };
                    let mut chosen = current_slot;
                    ui.horizontal(|ui| {
                        ui.label("AMS filament slot");
                        egui::ComboBox::from_id_salt("occurrence-ams-slot")
                            .selected_text(if chosen == 0 {
                                "Slot 1 (Primary)".to_owned()
                            } else {
                                format!("Slot {}", usize::from(chosen) + 1)
                            })
                            .show_ui(ui, |ui| {
                                for idx in 0..slot_count {
                                    let slot_u8 = idx as u8;
                                    let text = if idx == 0 {
                                        "Slot 1 (Primary)".to_owned()
                                    } else {
                                        format!("Slot {}", idx + 1)
                                    };
                                    ui.selectable_value(&mut chosen, slot_u8, text);
                                }
                            });
                    });
                    if chosen != current_slot {
                        let occupied_xy: Vec<([f64; 2], [f64; 2])> = scene
                            .occurrences
                            .iter()
                            .filter_map(|o| {
                                let b = scene.occurrence_bounds(o)?;
                                Some(([b.min[0], b.min[1]], [b.max[0], b.max[1]]))
                            })
                            .collect();
                        match intent_arc.set_bambu_ams_occurrence_slot(
                            occurrence.occurrence_id,
                            chosen,
                            &occupied_xy,
                        ) {
                            Ok(updated) => {
                                self.queued_manufacturing = Some(
                                    spiling_contracts::manufacturing::ManufacturingCommand::SetIntent {
                                        layout_id: project.layout_id.clone(),
                                        session_id: hello.session_id.clone(),
                                        base_revision: project.revision,
                                        intent: std::sync::Arc::new(updated),
                                    },
                                );
                            }
                            Err(err) => {
                                self.local_problem = Some(err.to_string());
                            }
                        }
                    }
                }
            },
        );
        if let Some(inspection) = &self.state.inspection
            && self.selected.as_ref() == Some(&inspection.reference)
        {
            let tokens = ui::Tokens::for_ui(ui);
            ui::property(
                ui,
                "Native surface",
                format!("{:?}", inspection.face.geometry.family),
                tokens,
            );
            ui::property(
                ui,
                "Source entity",
                format!(
                    "{} #{}",
                    inspection.face.source_surface_entity_kind, inspection.face.surface_face_entity
                ),
                tokens,
            );
            ui::property(
                ui,
                "Trim domain",
                format!(
                    "{} loops · {} holes",
                    inspection.face.geometry.domain.trim_loop_count,
                    inspection.face.geometry.domain.inner_loop_count
                ),
                tokens,
            );
            ui.collapsing("Exact native description", |ui| {
                ui.label(format!("{:#?}", inspection.face.geometry.analytic));
            });
        }
        ui.separator();
    }
}
