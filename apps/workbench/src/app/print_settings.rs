// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

//! New-job print settings: printer (shipped or My hardware) + material
//! (generic family or project filament) + quality + supports, created in one
//! step by the engine's CreateDefaultIntent and then edited like any intent.
//! The last choice is remembered only as a preselection for the next job;
//! the project's captured hardware and intent stay the authority.
use super::*;
use crate::host::LibraryAction;
use crate::host::hardware::{DefaultPrinter, HardwareAction};
use spiling_contracts::hardware::{HardwareCatalog, HardwareLibrary, HardwareSetupDefinition};
use spiling_contracts::library::LibraryFilamentSummary;
use spiling_contracts::manufacturing::*;
use spiling_contracts::project::{ProjectId, ProjectRevision};

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum PrinterKey {
    Shipped { id: String },
    Machine { id: String },
}
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum MaterialKey {
    Generic { family: String },
    Filament { id: String },
}
/// The last one-step choice: a preselection, never project authority.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub(super) struct Remembered {
    pub printer: PrinterKey,
    pub material: MaterialKey,
    pub quality: QualityPreset,
    #[serde(default)]
    pub priority: PrintPriority,
    pub supports: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub support_interface: Option<MaterialKey>,
}

#[derive(Default)]
pub(super) struct PrintSettingsUi {
    seeded: Option<(ProjectId, bool)>,
    printer: Option<PrinterKey>,
    material: Option<MaterialKey>,
    quality: Option<QualityPreset>,
    priority: Option<PrintPriority>,
    supports: Option<bool>,
    support_interface: Option<MaterialKey>,
    hardware_requested: bool,
    filaments_requested: Option<(ProjectId, ProjectRevision)>,
    /// The form differs from the plate's settings (or none exist yet).
    pub(super) changed: bool,
    /// Printed extent of the reviewed artifact.
    printed_size: Option<(spiling_contracts::geometry::SourceHash, Option<[f64; 3]>)>,
}

/// A configured machine's default plate and face (the shared contracts rule).
pub(super) fn machine_plate(
    hardware: &HardwareLibrary,
    machine: &str,
) -> Result<(String, String), String> {
    hardware.default_plate_face(machine)
}

pub(super) struct SeededSettings {
    pub printer: Option<PrinterKey>,
    pub material: Option<MaterialKey>,
    pub quality: Option<QualityPreset>,
    pub priority: PrintPriority,
    pub supports: bool,
    pub support_interface: Option<MaterialKey>,
}

/// The choice a current intent was created from, where it names one.
pub(super) fn seed_from_intent(
    intent: &ManufacturingIntent,
    catalog: Option<&HardwareCatalog>,
    personal: Option<&spiling_contracts::hardware::LibraryHardware>,
    filaments: &[LibraryFilamentSummary],
) -> SeededSettings {
    let printer = intent.hardware.as_ref().and_then(|h| {
        if let Some(p) = personal
            && let Some(machine) = p.hardware.machines.iter().find(|m| {
                m.configured_setup().is_ok_and(|s| *s == h.setup)
                    && machine_plate(&p.hardware, &m.id)
                        .is_ok_and(|(plate, face)| plate == h.plate.id && face == h.face)
            })
        {
            return Some(PrinterKey::Machine {
                id: machine.id.clone(),
            });
        }
        catalog
            .and_then(|c| {
                c.setups
                    .iter()
                    .find(|s| **s == h.setup && c.stock_capture(s).is_ok_and(|s| s == **h))
            })
            .map(|s| PrinterKey::Shipped { id: s.id.clone() })
    });
    let material = intent.material_profile.as_ref().map(|p| {
        let m = &p.selection.profile.material;
        filaments
            .iter()
            .find(|f| f.material.as_ref().is_some_and(|fm| fm.id == m.id))
            .map(|f| MaterialKey::Filament {
                id: f.entry.current.id.0.clone(),
            })
            .unwrap_or(MaterialKey::Generic {
                family: m.polymer_family.clone(),
            })
    });
    let support_interface = match &intent.printer.workflow {
        JobWorkflow::CompleteMarlin { job } => job.bambu_ams().and_then(|ams| {
            let slot_idx = ams.support_interface_slot?;
            let slot = ams.slots.get(usize::from(slot_idx))?;
            let family = generic_polymer_family(&slot.polymer_family)
                .map(str::to_owned)
                .unwrap_or_else(|| slot.polymer_family.clone());
            Some(MaterialKey::Generic { family })
        }),
        _ => None,
    };
    SeededSettings {
        printer,
        material,
        quality: QualityPreset::from_recipe_id(&intent.recipe.id),
        priority: intent.recipe.priority,
        supports: !matches!(intent.recipe.supports, SupportPolicy::Disabled),
        support_interface,
    }
}

fn setup_label(setup: &HardwareSetupDefinition) -> String {
    match setup.printer.capabilities.output_dialect {
        OutputDialect::BambuLabGcode3mfV1 => format!("{} (.gcode.3mf)", setup.label),
        _ => setup.label.clone(),
    }
}

impl Workbench {
    fn print_settings_printer(&self) -> Option<&HardwareSetupDefinition> {
        let hardware = &self.state.library.hardware;
        match self.print_settings.printer.as_ref()? {
            PrinterKey::Shipped { id } => hardware
                .catalog
                .as_ref()?
                .setups
                .iter()
                .find(|s| &s.id == id),
            PrinterKey::Machine { id } => hardware
                .personal
                .as_ref()?
                .hardware
                .machines
                .iter()
                .find(|m| &m.id == id)?
                .configured_setup()
                .ok(),
        }
    }

    /// The one-step form. Shown in Prepare › Printer.
    pub(super) fn print_settings_ui(&mut self, ui: &mut egui::Ui, writable: bool) {
        let (Some(project), Some(_)) = (self.state.project.clone(), self.state.hello.clone())
        else {
            return;
        };
        let intent = self.state.manufacturing.intent.clone();
        let library = self.state.library.clone();
        // Load the catalog once and the project's filaments once per revision.
        let current = (project.project_id.clone(), project.revision);
        if self.library.queued.is_none() {
            if library.hardware.catalog.is_none() && !self.print_settings.hardware_requested {
                self.print_settings.hardware_requested = true;
                self.library.queued = Some(LibraryAction::Hardware(HardwareAction::Refresh));
            } else if library.project_capture.as_ref() != Some(&current)
                && self.print_settings.filaments_requested.as_ref() != Some(&current)
            {
                self.print_settings.filaments_requested = Some(current);
                self.library.queued = Some(LibraryAction::Refresh(Default::default()));
            }
        }
        if library.hardware.catalog.is_none() {
            ui::group(ui, "Print settings");
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Loading printers…");
            });
            return;
        }
        // Seed once per project (and again when settings first appear).
        let key = (project.project_id.clone(), intent.is_some());
        if self.print_settings.seeded.as_ref() != Some(&key) {
            let s = &mut self.print_settings;
            s.seeded = Some(key);
            if let Some(intent) = &intent {
                let seeded = seed_from_intent(
                    intent,
                    library.hardware.catalog.as_ref(),
                    library.hardware.personal.as_ref(),
                    &library.project,
                );
                s.printer = seeded.printer.or(s.printer.take());
                s.material = seeded.material.or(s.material.take());
                s.quality = seeded.quality.or(s.quality);
                s.priority = Some(seeded.priority);
                s.supports = Some(seeded.supports);
                s.support_interface = seeded.support_interface;
            } else if let Some(r) = &self.prefs.new_job {
                s.printer.get_or_insert(r.printer.clone());
                s.material.get_or_insert(r.material.clone());
                s.quality.get_or_insert(r.quality);
                s.priority.get_or_insert(r.priority);
                s.supports.get_or_insert(r.supports);
                if s.support_interface.is_none() {
                    s.support_interface = r.support_interface.clone();
                }
            }
        }
        // Printer.
        let catalog = library.hardware.catalog.clone();
        let personal = library.hardware.personal.clone();
        let printer_text = self
            .print_settings_printer()
            .map(|s| match &self.print_settings.printer {
                Some(PrinterKey::Machine { id }) => personal
                    .as_ref()
                    .and_then(|p| p.hardware.machines.iter().find(|m| &m.id == id))
                    .map_or_else(
                        || s.label.clone(),
                        |m| format!("{} · {}", m.nickname, s.label),
                    ),
                _ => s.label.clone(),
            })
            .unwrap_or_else(|| "Choose…".into());
        let filaments = library.project.clone();
        let material_text = match &self.print_settings.material {
            Some(MaterialKey::Generic { family }) => format!("Generic {family}"),
            Some(MaterialKey::Filament { id }) => filaments
                .iter()
                .find(|f| &f.entry.current.id.0 == id)
                .map_or_else(|| "Filament not in this project".into(), |f| f.name.clone()),
            None => "Choose…".into(),
        };
        let mut problem = None;
        let tokens = ui::Tokens::for_ui(ui);
        egui::Grid::new("print-settings")
            .num_columns(2)
            .spacing([12.0, 8.0])
            .min_col_width(64.0)
            .show(ui, |ui| {
                ui.label(egui::RichText::new("Printer").color(tokens.muted));
                egui::ComboBox::from_id_salt("printer")
                    .height(480.0)
                    .width(ui.available_width().min(260.0))
                    .selected_text(printer_text)
                    .show_ui(ui, |ui| {
                        if let Some(catalog) = &catalog {
                            for s in catalog
                                .setups
                                .iter()
                                .filter(|s| s.offers_default_settings())
                            {
                                ui.selectable_value(
                                    &mut self.print_settings.printer,
                                    Some(PrinterKey::Shipped { id: s.id.clone() }),
                                    setup_label(s),
                                );
                            }
                        } else {
                            ui.spinner();
                        }
                        if let Some(p) = &personal {
                            let configured: Vec<_> = p
                                .hardware
                                .machines
                                .iter()
                                .filter_map(|m| m.configured_setup().ok().map(|s| (m, s)))
                                .collect();
                            if !configured.is_empty() {
                                ui.separator();
                                ui.weak("My hardware");
                            }
                            for (m, s) in configured {
                                ui.selectable_value(
                                    &mut self.print_settings.printer,
                                    Some(PrinterKey::Machine { id: m.id.clone() }),
                                    format!("{} · {}", m.nickname, s.label),
                                );
                            }
                        }
                    });
                ui.end_row();
                if let Some(setup) = self.print_settings_printer() {
                    let e = &setup.printer.build_envelope;
                    ui.label("");
                    ui.label(
                        egui::RichText::new(format!(
                            "{:.0} × {:.0} × {:.0} mm · {:.2} mm nozzle{}",
                            e.max[0] - e.min[0],
                            e.max[1] - e.min[1],
                            e.max[2] - e.min[2],
                            setup.printer.nozzle_diameter_mm,
                            if setup.printer.capabilities.output_dialect
                                == OutputDialect::BambuLabGcode3mfV1
                            {
                                " · .gcode.3mf"
                            } else {
                                ""
                            }
                        ))
                        .small()
                        .color(tokens.muted),
                    );
                    ui.end_row();
                }
                ui.label(egui::RichText::new("Material").color(tokens.muted));
                egui::ComboBox::from_id_salt("material")
                    .height(480.0)
                    .width(ui.available_width().min(260.0))
                    .selected_text(material_text)
                    .show_ui(ui, |ui| {
                        for family in GENERIC_FAMILIES {
                            ui.selectable_value(
                                &mut self.print_settings.material,
                                Some(MaterialKey::Generic {
                                    family: family.into(),
                                }),
                                format!("Generic {family}"),
                            );
                        }
                        if !filaments.is_empty() {
                            ui.separator();
                            ui.weak("This project");
                        }
                        for f in &filaments {
                            ui.selectable_value(
                                &mut self.print_settings.material,
                                Some(MaterialKey::Filament {
                                    id: f.entry.current.id.0.clone(),
                                }),
                                f.name.clone(),
                            );
                        }
                    });
                ui.end_row();
                let nozzle = self
                    .print_settings_printer()
                    .map(|s| s.printer.nozzle_diameter_mm);
                let quality = self
                    .print_settings
                    .quality
                    .get_or_insert(QualityPreset::Standard);
                ui.label(egui::RichText::new("Layer").color(tokens.muted));
                ui.horizontal(|ui| {
                    for q in QualityPreset::ALL {
                        let text = match nozzle {
                            Some(n) => format!("{:.2} mm", q.layer_height_mm(n)),
                            None => q.label().into(),
                        };
                        ui.selectable_value(quality, q, text)
                            .on_hover_text(q.label());
                    }
                });
                ui.end_row();
                let priority = self
                    .print_settings
                    .priority
                    .get_or_insert(PrintPriority::Balanced);
                ui.label(egui::RichText::new("Priority").color(tokens.muted));
                egui::ComboBox::from_id_salt("print-priority")
                    .width(ui.available_width().min(260.0))
                    .selected_text(priority.label())
                    .show_ui(ui, |ui| {
                        for p in PrintPriority::ALL {
                            ui.selectable_value(priority, p, p.label());
                        }
                    });
                ui.end_row();
                ui.label(egui::RichText::new("Supports").color(tokens.muted));
                // The shared default (as the CLI): Auto where the printer
                // generates supports, else Off; Auto is not offered there.
                let capable = self
                    .print_settings_printer()
                    .is_none_or(|s| s.printer.capabilities.generated_supports);
                let default_auto = self.print_settings_printer().is_none_or(|s| {
                    SupportChoice::default_for(&s.printer) == SupportChoice::Automatic
                });
                let supports = self.print_settings.supports.get_or_insert(default_auto);
                if !capable {
                    *supports = false;
                }
                let supports_enabled = *supports;
                ui.horizontal(|ui| {
                    ui.add_enabled_ui(capable, |ui| {
                        ui.selectable_value(supports, true, "Auto")
                            .on_disabled_hover_text("This printer has no generated supports");
                    });
                    ui.selectable_value(supports, false, "Off");
                });
                ui.end_row();
                let ams_capable = self.print_settings_printer().is_some_and(|s| {
                    s.printer.capabilities.output_dialect == OutputDialect::BambuLabGcode3mfV1
                });
                if ams_capable && supports_enabled {
                    let body_family: Option<String> = match &self.print_settings.material {
                        Some(MaterialKey::Generic { family }) => Some(family.clone()),
                        Some(MaterialKey::Filament { id }) => filaments
                            .iter()
                            .find(|f| &f.entry.current.id.0 == id)
                            .and_then(|f| f.material.as_ref())
                            .map(|m| m.polymer_family.clone()),
                        None => None,
                    };
                    let interface_text = match &self.print_settings.support_interface {
                        None => "Same as body".to_string(),
                        Some(MaterialKey::Generic { family }) => {
                            if body_family
                                .as_deref()
                                .is_some_and(|bf| BambuAms::is_dissimilar_release_pair(bf, family))
                            {
                                format!("Generic {family} · release")
                            } else {
                                format!("Generic {family}")
                            }
                        }
                        Some(MaterialKey::Filament { id }) => filaments
                            .iter()
                            .find(|f| &f.entry.current.id.0 == id)
                            .map_or_else(
                                || "Filament not in this project".into(),
                                |f| f.name.clone(),
                            ),
                    };
                    ui.label(egui::RichText::new("Interface").color(tokens.muted));
                    egui::ComboBox::from_id_salt("support-interface")
                        .height(360.0)
                        .width(ui.available_width().min(260.0))
                        .selected_text(interface_text)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut self.print_settings.support_interface,
                                None,
                                "Same as body",
                            );
                            ui.separator();
                            for family in GENERIC_FAMILIES {
                                let label = if body_family.as_deref().is_some_and(|bf| {
                                    BambuAms::is_dissimilar_release_pair(bf, family)
                                }) {
                                    format!("Generic {family} · release")
                                } else {
                                    format!("Generic {family}")
                                };
                                ui.selectable_value(
                                    &mut self.print_settings.support_interface,
                                    Some(MaterialKey::Generic {
                                        family: family.into(),
                                    }),
                                    label,
                                );
                            }
                            if !filaments.is_empty() {
                                ui.separator();
                                ui.weak("This project");
                            }
                            for f in &filaments {
                                ui.selectable_value(
                                    &mut self.print_settings.support_interface,
                                    Some(MaterialKey::Filament {
                                        id: f.entry.current.id.0.clone(),
                                    }),
                                    f.name.clone(),
                                );
                            }
                        });
                    ui.end_row();
                    if self.print_settings.support_interface.is_some() {
                        ui.label("");
                        ui.label(
                            egui::RichText::new("Bambu AMS · 2 slots + prime tower")
                                .small()
                                .color(tokens.muted),
                        );
                        ui.end_row();
                    }
                }
            });
        let setup = self.print_settings_printer().cloned();
        let ams_capable = setup.as_ref().is_some_and(|s| {
            s.printer.capabilities.output_dialect == OutputDialect::BambuLabGcode3mfV1
        });
        let effective_interface = if ams_capable && self.print_settings.supports.unwrap_or(true) {
            self.print_settings.support_interface.clone()
        } else {
            None
        };
        if setup.is_some()
            && let (Some(PrinterKey::Machine { id }), Some(p)) =
                (&self.print_settings.printer, &personal)
            && let Err(reason) = machine_plate(&p.hardware, id)
        {
            problem = Some(reason);
        }
        let resolve_material_key = |key: &MaterialKey| match key {
            MaterialKey::Generic { family } => Some(DefaultMaterialChoice::Generic {
                polymer_family: family.clone(),
            }),
            MaterialKey::Filament { id } => filaments
                .iter()
                .find(|f| &f.entry.current.id.0 == id)
                .map(|f| DefaultMaterialChoice::ProjectFilament {
                    reference: f.entry.current.clone(),
                    profile_id: None,
                }),
        };
        let material = self
            .print_settings
            .material
            .as_ref()
            .and_then(resolve_material_key);
        let support_interface_material =
            effective_interface.as_ref().and_then(resolve_material_key);
        let printer = match &self.print_settings.printer {
            Some(PrinterKey::Shipped { id }) => Some(DefaultPrinter::Shipped(id.clone())),
            Some(PrinterKey::Machine { id }) => personal.as_ref().and_then(|p| {
                machine_plate(&p.hardware, id)
                    .ok()
                    .map(|(plate, face)| DefaultPrinter::Machine {
                        expected: p.identity.clone(),
                        machine: id.clone(),
                        plate,
                        face,
                    })
            }),
            None => None,
        };
        let reason = if !writable {
            Some("Read-only or busy".to_string())
        } else if let Some(reason) = self.slice_draft_reason() {
            Some(reason.into())
        } else if setup.is_none() {
            Some("Choose a printer".into())
        } else if material.is_none() {
            Some("Choose a material".into())
        } else {
            problem.clone()
        };
        // Settings created from this exact choice need no new request; the
        // pane's Slice action then slices them.
        let unchanged = intent.as_ref().is_some_and(|intent| {
            let seeded = seed_from_intent(
                intent,
                library.hardware.catalog.as_ref(),
                library.hardware.personal.as_ref(),
                &library.project,
            );
            seeded.printer.is_some()
                && seeded.printer == self.print_settings.printer
                && seeded.material == self.print_settings.material
                && seeded.quality == self.print_settings.quality
                && Some(seeded.priority) == self.print_settings.priority
                && Some(seeded.supports) == self.print_settings.supports
                && seeded.support_interface == effective_interface
        });
        self.print_settings.changed = !unchanged;
        ui.add_space(8.0);
        if !unchanged {
            let slicing = self.slicing();
            if ui::primary(
                ui,
                if slicing { "Slicing…" } else { "Slice plate" },
                if slicing { Some("") } else { reason.as_deref() },
            ) && let (Some(printer), Some(material)) = (printer, material)
            {
                let request = DefaultIntentRequest {
                    material,
                    quality: self
                        .print_settings
                        .quality
                        .unwrap_or(QualityPreset::Standard),
                    supports: if self.print_settings.supports.unwrap_or(true) {
                        SupportChoice::Automatic
                    } else {
                        SupportChoice::Off
                    },
                    support_interface_material,
                    priority: self
                        .print_settings
                        .priority
                        .unwrap_or(PrintPriority::Balanced),
                };
                self.prefs.new_job = Some(Remembered {
                    printer: self.print_settings.printer.clone().expect("chosen printer"),
                    material: self
                        .print_settings
                        .material
                        .clone()
                        .expect("chosen material"),
                    quality: request.quality,
                    priority: request.priority,
                    supports: request.supports == SupportChoice::Automatic,
                    support_interface: effective_interface,
                });
                self.library.queued =
                    Some(LibraryAction::Hardware(HardwareAction::DefaultSettings {
                        project: project.project_id.clone(),
                        layout_id: project.layout_id.clone(),
                        base: project.revision,
                        printer,
                        request,
                    }));
                self.slice = Some(super::slice::SliceRun::after_settings(self.state.serial));
            }
        }
        ui.add_space(4.0);
        egui::CollapsingHeader::new("More")
            .id_salt("print-settings-more")
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Custom printer…").clicked() {
                        self.choose_hardware();
                    }
                    if ui.button("Filament…").clicked() {
                        self.choose_filament();
                    }
                });
                self.hardware_summary(ui);
                ui.horizontal_wrapped(|ui| {
                    self.button(ui, Action::LoadIntent);
                    self.button(ui, Action::Library);
                });
            });
    }

    /// The few numbers a person decides on: time, filament, weight, cost, layers and size.
    pub(super) fn job_headline(
        &mut self,
        ui: &mut egui::Ui,
        intent: &ManufacturingIntent,
        report: &VerificationReport,
        plan: &NormalizedPrintPlan,
        artifact: &spiling_contracts::geometry::SourceHash,
    ) {
        let tokens = ui::Tokens::for_ui(ui);
        // One scan per artifact; a large plate is not rescanned every frame.
        let size = match &self.print_settings.printed_size {
            Some((k, size)) if k == artifact => *size,
            _ => {
                let size = printed_size(plan);
                self.print_settings.printed_size = Some((artifact.clone(), size));
                size
            }
        };
        let time = report
            .estimated_seconds
            .map_or_else(|| "Unavailable".into(), duration);
        ui.weak("Estimated time");
        ui.label(egui::RichText::new(time).size(24.0).strong());
        let mass = estimate_filament_mass(intent, report);
        let goal = &report.layer_height;
        let layers = if goal.realized_max_mm - goal.realized_min_mm > 0.0005 {
            format!(
                "{} · {:.2}–{:.2} mm",
                plan.layers.len(),
                goal.realized_min_mm,
                goal.realized_max_mm
            )
        } else {
            format!("{} × {:.2} mm", plan.layers.len(), goal.selected_mm)
        };
        egui::Grid::new("job-headline")
            .num_columns(2)
            .spacing([16.0, 4.0])
            .show(ui, |ui| {
                let row = |ui: &mut egui::Ui, k: &str, v: String| {
                    ui.label(egui::RichText::new(k).color(tokens.muted));
                    ui.label(v);
                    ui.end_row();
                };
                let filament_line = match (mass.total_weight_g, mass.estimated_cost_usd) {
                    (Some(g), Some(cost)) => {
                        format!(
                            "{g:.1} g · {:.2} m · ${cost:.2}",
                            mass.total_length_mm / 1000.0
                        )
                    }
                    (Some(g), None) => format!("{g:.1} g · {:.2} m", mass.total_length_mm / 1000.0),
                    (None, _) => format!("{:.2} m", mass.total_length_mm / 1000.0),
                };
                row(ui, "Filament", filament_line);
                if report.support_filament_length_mm > 0.0 {
                    let support_line = match mass.support_weight_g {
                        Some(g) => format!(
                            "{g:.1} g · {:.2} m",
                            report.support_filament_length_mm / 1000.0
                        ),
                        None => format!("{:.2} m", report.support_filament_length_mm / 1000.0),
                    };
                    row(ui, "Support", support_line);
                }
                if let Some(ams) = &report.ams {
                    let extra_str = match mass.ams_extra_weight_g {
                        Some(g) => {
                            format!("{g:.1} g ({:.2} m)", mass.ams_extra_length_mm / 1000.0)
                        }
                        None => format!("{:.2} m", mass.ams_extra_length_mm / 1000.0),
                    };
                    row(
                        ui,
                        "AMS",
                        format!("{} changes · {extra_str} flush/tower", ams.change_count),
                    );
                }
                row(ui, "Layers", layers);
                if let Some(size) = size {
                    row(
                        ui,
                        "Size",
                        format!("{:.1} × {:.1} × {:.1} mm", size[0], size[1], size[2]),
                    );
                }
            });
    }

    /// The ordinary-job summary of a verified program: estimate, filament and
    /// the reported slowdowns and limitations.
    pub(super) fn job_summary(
        &self,
        ui: &mut egui::Ui,
        intent: &ManufacturingIntent,
        report: &VerificationReport,
    ) {
        ui::group(ui, "Print job");
        let tokens = ui::Tokens::for_ui(ui);
        if let Some(seconds) = report.estimated_seconds {
            ui::property(ui, "Estimated time", duration(seconds), tokens);
        } else if report.job_time.is_none() {
            ui::property(ui, "Estimated time", "Not estimated", tokens);
        }
        let mass = estimate_filament_mass(intent, report);
        let fmt_qty = |mm: f64, g: Option<f64>| match g {
            Some(w) => format!("{w:.1} g ({:.2} m)", mm / 1000.0),
            None => format!("{:.2} m", mm / 1000.0),
        };
        ui::property(
            ui,
            "Filament",
            format!(
                "{} ({} part, {} support{}, {} priming{})",
                fmt_qty(mass.total_length_mm, mass.total_weight_g),
                fmt_qty(mass.part_length_mm, mass.part_weight_g),
                fmt_qty(mass.support_length_mm, mass.support_weight_g),
                if mass.adhesion_length_mm > 0.0 {
                    format!(
                        ", {} adhesion",
                        fmt_qty(mass.adhesion_length_mm, mass.adhesion_weight_g)
                    )
                } else {
                    String::new()
                },
                fmt_qty(mass.priming_length_mm, mass.priming_weight_g),
                if mass.ams_extra_length_mm > 0.0 {
                    format!(
                        ", {} AMS flush/tower",
                        fmt_qty(mass.ams_extra_length_mm, mass.ams_extra_weight_g)
                    )
                } else {
                    String::new()
                }
            ),
            tokens,
        );
        if let Some(cost) = mass.estimated_cost_usd {
            let rate = mass
                .cost_per_kg_usd
                .map_or_else(String::new, |r| format!(" (at ${r:.2}/kg)"));
            ui::property(ui, "Estimated cost", format!("${cost:.2}{rate}"), tokens);
        }
        if let Some(ams) = &report.ams {
            ui::property(
                ui,
                "Bambu AMS",
                format!(
                    "{} mid-print switches · {} tower layers",
                    ams.change_count, ams.tower_layers
                ),
                tokens,
            );
            for slot in &mass.slots {
                let mut detail = fmt_qty(slot.length_mm, slot.weight_g);
                if let Some(c) = slot.cost_usd {
                    detail.push_str(&format!(" · ${c:.2}"));
                }
                ui::property(
                    ui,
                    &format!(
                        "AMS slot {} ({})",
                        usize::from(slot.slot) + 1,
                        slot.polymer_family
                    ),
                    detail,
                    tokens,
                );
            }
        }
        if report.flow_limited_segments > 0 {
            ui.label(format!(
                "Slowed to the volumetric flow limit on {} segments",
                report.flow_limited_segments
            ));
        }
        if report.cooling_slowed_layers > 0 {
            ui.label(format!(
                "Slowed for minimum layer time on {} layers (down to {:.0} %)",
                report.cooling_slowed_layers,
                report.minimum_cooling_scale * 100.0
            ));
        }
        egui::CollapsingHeader::new(format!("Limitations ({})", report.limitations.len()))
            .id_salt("job-limitations")
            .show(ui, |ui| {
                for row in &report.limitations {
                    ui.add(egui::Label::new(row).wrap());
                }
            });
    }
}

/// Extent of the printed part itself: model deposition, without skirt, brim
/// or support.
fn printed_size(plan: &NormalizedPrintPlan) -> Option<[f64; 3]> {
    let mut lo = [f64::INFINITY; 3];
    let mut hi = [f64::NEG_INFINITY; 3];
    for layer in &plan.layers {
        for path in layer
            .paths
            .iter()
            .filter(|p| !p.kind.is_adhesion() && !p.kind.is_support())
        {
            let r = match &path.width {
                WidthProfile::Constant { width_mm } => *width_mm,
                WidthProfile::PerEdge { widths_mm } => {
                    widths_mm.iter().copied().fold(0.0, f64::max)
                }
            } * 0.5;
            for p in &path.points_mm {
                for a in 0..2 {
                    lo[a] = lo[a].min(p[a] - r);
                    hi[a] = hi[a].max(p[a] + r);
                }
            }
            lo[2] = lo[2].min(path.physical_z_mm[0]);
            hi[2] = hi[2].max(path.physical_z_mm[1]);
        }
    }
    (hi[0] > lo[0]).then(|| [hi[0] - lo[0], hi[1] - lo[1], hi[2] - lo[2]])
}

pub(super) fn duration(seconds: f64) -> String {
    let total = seconds.round().max(0.0) as u64;
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 {
        format!("{h} h {m:02} min")
    } else if m > 0 {
        format!("{m} min {s:02} s")
    } else {
        format!("{s} s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spiling_contracts::hardware::builtin_catalog;
    #[test]
    fn durations_read_like_a_slicer() {
        assert_eq!(duration(42.4), "42 s");
        assert_eq!(duration(284.5), "4 min 45 s");
        assert_eq!(duration(3600.0 * 2.0 + 61.0), "2 h 01 min");
    }
    #[test]
    fn a_created_intent_seeds_its_own_choice() {
        let catalog = builtin_catalog().unwrap();
        let setup = catalog.find_setup("prusa.mk4s.04").unwrap();
        let hardware = std::sync::Arc::new(catalog.stock_capture(setup).unwrap());
        let intent = spiling_manufacturing_free_intent(hardware);
        let seeded = seed_from_intent(&intent, Some(&catalog), None, &[]);
        assert_eq!(
            seeded.printer,
            Some(PrinterKey::Shipped {
                id: "prusa.mk4s.04".into()
            })
        );
        assert_eq!(
            seeded.material,
            Some(MaterialKey::Generic {
                family: "PLA".into()
            })
        );
        assert_eq!(seeded.quality, Some(QualityPreset::Fine));
        assert!(!seeded.supports);
        assert_eq!(seeded.support_interface, None);
        let remembered = Remembered {
            printer: seeded.printer.unwrap(),
            material: seeded.material.unwrap(),
            quality: QualityPreset::Fine,
            priority: PrintPriority::Surface,
            supports: seeded.supports,
            support_interface: Some(MaterialKey::Generic {
                family: "PETG".into(),
            }),
        };
        let json = serde_json::to_string(&remembered).unwrap();
        assert_eq!(
            serde_json::from_str::<Remembered>(&json).unwrap(),
            remembered
        );
        // Existing prefs without support_interface remain readable.
        let legacy = r#"{"printer":{"kind":"shipped","id":"bambulab.a1.04"},"material":{"kind":"generic","family":"PLA"},"quality":"standard","supports":true}"#;
        assert_eq!(
            serde_json::from_str::<Remembered>(legacy)
                .unwrap()
                .support_interface,
            None
        );

        // A Bambu AMS intent seeds its support-interface material slot.
        let a1 = catalog.find_setup("bambulab.a1.04").unwrap();
        let mut ams_intent = spiling_manufacturing_free_intent(std::sync::Arc::new(
            catalog.stock_capture(a1).unwrap(),
        ));
        ams_intent.printer = a1.printer.clone();
        if let JobWorkflow::CompleteMarlin { job } = &mut ams_intent.printer.workflow {
            let slots = vec![
                AmsSlot {
                    polymer_family: "PLA".into(),
                    display_srgb: None,
                    filament_diameter_mm: 1.75,
                    nozzle_temperature_c: job.nozzle_temperature_c,
                    first_layer_nozzle_temperature_c: job.first_layer_nozzle_temperature_c,
                    flush_temperature_c: job.nozzle_temperature_c,
                    flush_volumetric_speed_mm3_s: 12.0,
                    cost_per_kg_usd: None,
                },
                AmsSlot {
                    polymer_family: "PETG".into(),
                    display_srgb: None,
                    filament_diameter_mm: 1.75,
                    nozzle_temperature_c: 245.0,
                    first_layer_nozzle_temperature_c: 245.0,
                    flush_temperature_c: 245.0,
                    flush_volumetric_speed_mm3_s: 10.0,
                    cost_per_kg_usd: None,
                },
            ];
            let flush = BambuAms::default_flush_matrix(&slots);
            job.enable_bambu_ams(BambuAms {
                slots,
                support_slot: None,
                support_interface_slot: Some(1),
                occurrence_slots: Vec::new(),
                flush_volumes_mm3: flush,
                prime_tower: None,
                flush_into_infill: false,
                flush_into_support: false,
            })
            .unwrap();
        }
        let seeded_ams = seed_from_intent(&ams_intent, Some(&catalog), None, &[]);
        assert_eq!(
            seeded_ams.support_interface,
            Some(MaterialKey::Generic {
                family: "PETG".into()
            })
        );
    }
    /// A defaults-shaped intent without depending on the manufacturing crate:
    /// the shipped Marlin-reference fixture with the MK4S capture.
    fn spiling_manufacturing_free_intent(
        hardware: std::sync::Arc<spiling_contracts::hardware::ProjectHardwareCapture>,
    ) -> ManufacturingIntent {
        let mut intent = decode_intent(include_bytes!(
            "../../../../fixtures/manufacturing/complete-sparse.intent.json"
        ))
        .unwrap();
        intent.hardware = Some(hardware);
        intent.recipe.id = QualityPreset::Fine.recipe_id();
        intent.recipe.supports = SupportPolicy::Disabled;
        let mut selection: MaterialProfileSelection = serde_json::from_slice(include_bytes!(
            "../../../../fixtures/manufacturing/material-profile-a.json"
        ))
        .unwrap();
        selection.profile.material.polymer_family = "PLA".into();
        intent.material_profile = Some(ResolvedMaterialProfile {
            resolver_version: MATERIAL_RESOLVER_VERSION,
            selection,
        });
        intent
    }
}
