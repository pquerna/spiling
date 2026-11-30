// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

use crate::ui;
use spiling_contracts::manufacturing::*;

pub(super) fn prepared(value: &ManufacturingIntent) -> Result<ManufacturingIntent, String> {
    let mut result = value.clone();
    let normalize = result.recipe.seam_policy.validate().is_err();
    if let SeamPolicy::PreferredBuildDirection { xy } = &mut result.recipe.seam_policy
        && normalize
    {
        let scale = xy[0].abs().max(xy[1].abs());
        if !xy.iter().all(|v| v.is_finite()) || !scale.is_finite() || scale == 0.0 {
            return Err(
                "Preferred seam direction requires a finite nonzero build XY vector".into(),
            );
        }
        let x = xy[0] / scale;
        let y = xy[1] / scale;
        let length = x.hypot(y);
        *xy = [x / length, y / length].map(|v| if v == 0.0 { 0.0 } else { v });
    }
    result.validate().map_err(|e| e.to_string())?;
    Ok(result)
}

/// Selecting a pattern never changes the density; the engine refuses a
/// combination it cannot make (the same refusal the CLI gets).
fn select_infill(recipe: &mut PlanarPrintRecipe, policy: SparseInfillPolicy) {
    recipe.sparse_infill = policy;
}

pub(super) fn fields(ui: &mut egui::Ui, intent: &mut ManufacturingIntent) {
    egui::CollapsingHeader::new(format!("Wall limits · {:.2}–{:.2} mm", intent.printer.deposition_limits.min_bead_width_mm, intent.printer.deposition_limits.max_bead_width_mm)).id_salt("wall-limits").show(ui,|ui|{
        ui.add_enabled_ui(intent.material_profile.is_none(), |ui| { ui::number(ui,"Filament diameter (mm)",&mut intent.recipe.filament_diameter_mm,0.01); });
        ui::number(ui,"Minimum wall width (mm)",&mut intent.printer.deposition_limits.min_bead_width_mm,0.01);
        ui::number(ui,"Maximum wall width (mm)",&mut intent.printer.deposition_limits.max_bead_width_mm,0.01);
        ui.horizontal(|ui| {
            ui.label("Wall order");
            let order_label = |o: WallOrderPolicy| match o {
                WallOrderPolicy::Auto => "Auto",
                WallOrderPolicy::InnerFirst => "Inner first",
                WallOrderPolicy::OuterFirst => "Outer first",
                WallOrderPolicy::InnerOuterInner => "Inner / Outer / Inner",
            };
            egui::ComboBox::from_id_salt("wall-order-policy")
                .selected_text(order_label(intent.recipe.wall_order))
                .show_ui(ui, |ui| {
                    for variant in [
                        WallOrderPolicy::Auto,
                        WallOrderPolicy::InnerFirst,
                        WallOrderPolicy::OuterFirst,
                        WallOrderPolicy::InnerOuterInner,
                    ] {
                        ui.selectable_value(&mut intent.recipe.wall_order, variant, order_label(variant));
                    }
                });
        });
        ui.weak("Declared software limits; native admission and actual-program verification remain mandatory.");
    });
    if let Some(profile) = intent.material_profile.as_mut() {
        let price_label = profile
            .selection
            .cost_per_kg_usd
            .map_or_else(|| "Unset".into(), |c| format!("${c:.2}/kg"));
        egui::CollapsingHeader::new(format!("Filament cost · {price_label}"))
            .id_salt("filament-cost-policy")
            .show(ui, |ui| {
                let mut enabled = profile.selection.cost_per_kg_usd.is_some();
                if ui.checkbox(&mut enabled, "Estimate spool cost ($/kg)").changed() {
                    profile.selection.cost_per_kg_usd = if enabled { Some(20.0) } else { None };
                    if let JobWorkflow::CompleteMarlin { job } = &mut intent.printer.workflow
                        && let Some(DeliveryPackage::BambuGcode3mf {
                            ams: Some(ams), ..
                        }) = &mut job.delivery
                        && let Some(slot0) = ams.slots.first_mut()
                    {
                        slot0.cost_per_kg_usd = profile.selection.cost_per_kg_usd;
                    }
                }
                if let Some(cost) = profile.selection.cost_per_kg_usd.as_mut() {
                    ui::number(ui, "Spool price ($/kg)", cost, 0.5);
                    *cost = cost.clamp(0.0, 100_000.0);
                    if let JobWorkflow::CompleteMarlin { job } = &mut intent.printer.workflow
                        && let Some(DeliveryPackage::BambuGcode3mf {
                            ams: Some(ams), ..
                        }) = &mut job.delivery
                        && let Some(slot0) = ams.slots.first_mut()
                    {
                        slot0.cost_per_kg_usd = Some(*cost);
                    }
                }
                ui.weak("Used with polymer density for weight and cost estimates; never alters slicing.");
            });
    }
    if matches!(intent.printer.workflow, JobWorkflow::CompleteMarlin { .. }) {
        let dialect = intent.printer.capabilities.output_dialect;
        let pause_summary = if intent.recipe.layer_pauses.is_empty() {
            "None".into()
        } else {
            format!("{} scheduled", intent.recipe.layer_pauses.len())
        };
        egui::CollapsingHeader::new(format!("Layer pauses · {pause_summary}"))
            .id_salt("layer-pauses-policy")
            .show(ui, |ui| {
                let mut remove_idx = None;
                for (i, pause) in intent.recipe.layer_pauses.iter().enumerate() {
                    let kind_label = match pause.kind {
                        LayerPauseKind::Pause => "Pause",
                        LayerPauseKind::FilamentChange => "Swap",
                    };
                    let cmd = dialect.layer_pause_gcode(pause.kind).unwrap_or("—");
                    ui.horizontal_wrapped(|ui| {
                        let msg_suffix = pause
                            .message
                            .as_deref()
                            .map_or_else(String::new, |m| format!(" · \"{m}\""));
                        ui.label(format!(
                            "Layer {} · {kind_label} ({cmd}){msg_suffix}",
                            pause.layer_index + 1
                        ));
                        if ui.small_button("Remove").clicked() {
                            remove_idx = Some(i);
                        }
                    });
                }
                if let Some(i) = remove_idx {
                    intent.recipe.layer_pauses.remove(i);
                }
                let layer_id = ui.make_persistent_id("new-layer-pause-layer");
                let kind_id = ui.make_persistent_id("new-layer-pause-kind");
                let msg_id = ui.make_persistent_id("new-layer-pause-msg");
                let mut new_layer_1based: u32 = ui
                    .data_mut(|d| d.get_temp::<u32>(layer_id))
                    .unwrap_or(2)
                    .max(2);
                let mut is_swap: bool = ui
                    .data_mut(|d| d.get_temp::<bool>(kind_id))
                    .unwrap_or(false);
                let mut new_msg: String = ui
                    .data_mut(|d| d.get_temp::<String>(msg_id))
                    .unwrap_or_default();
                ui.horizontal_wrapped(|ui| {
                    ui.label("Layer");
                    ui.add(egui::DragValue::new(&mut new_layer_1based).range(2..=100_000));
                    ui.selectable_value(&mut is_swap, false, "Pause");
                    ui.selectable_value(&mut is_swap, true, "Swap");
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label("Note");
                    ui.add(
                        egui::TextEdit::singleline(&mut new_msg)
                            .hint_text("Optional M117")
                            .desired_width(96.0),
                    );
                    if ui.button("Add").clicked() {
                        let trimmed = new_msg.trim();
                        let pause = LayerPause {
                            layer_index: new_layer_1based.saturating_sub(1),
                            kind: if is_swap {
                                LayerPauseKind::FilamentChange
                            } else {
                                LayerPauseKind::Pause
                            },
                            message: (!trimmed.is_empty()).then(|| trimmed.to_owned()),
                        };
                        if pause.validate().is_ok() {
                            intent
                                .recipe
                                .layer_pauses
                                .retain(|lp| lp.layer_index != pause.layer_index);
                            intent.recipe.layer_pauses.push(pause);
                            intent
                                .recipe
                                .layer_pauses
                                .sort_by_key(|lp| lp.layer_index);
                            new_msg.clear();
                        }
                    }
                });
                ui.data_mut(|d| {
                    d.insert_temp(layer_id, new_layer_1based);
                    d.insert_temp(kind_id, is_swap);
                    d.insert_temp(msg_id, new_msg);
                });
                ui.weak("Inserted right before the chosen layer starts (layer numbers are 1-based; layer 1 cannot be paused).");
            });
    }
    if let JobWorkflow::CompleteMarlin { job } = &mut intent.printer.workflow {
        let dialect = intent.printer.capabilities.output_dialect;
        let start_count = job.lifecycle.custom_start_lines().len();
        let end_count = job.lifecycle.custom_end_lines().len();
        let summary = match (start_count, end_count) {
            (0, 0) => "Default".into(),
            (s, 0) => format!("+{s} start"),
            (0, e) => format!("+{e} end"),
            (s, e) => format!("+{s} start · +{e} end"),
        };
        egui::CollapsingHeader::new(format!("Custom G-code · {summary}"))
            .id_salt("custom-gcode-policy")
            .show(ui, |ui| {
                let start_id = ui.make_persistent_id("custom-start-gcode-buf");
                let end_id = ui.make_persistent_id("custom-end-gcode-buf");
                let err_id = ui.make_persistent_id("custom-gcode-err");
                let mut start_buf: String = ui
                    .data_mut(|d| d.get_temp::<String>(start_id))
                    .unwrap_or_else(|| job.lifecycle.custom_start_lines().join("\n"));
                let mut end_buf: String = ui
                    .data_mut(|d| d.get_temp::<String>(end_id))
                    .unwrap_or_else(|| job.lifecycle.custom_end_lines().join("\n"));
                let mut err_msg: Option<String> = ui.data_mut(|d| d.get_temp::<String>(err_id));

                ui.label("Start G-code (before prime line)");
                let start_changed = ui
                    .add(
                        egui::TextEdit::multiline(&mut start_buf)
                            .code_editor()
                            .desired_rows(3)
                            .desired_width(f32::INFINITY)
                            .hint_text("e.g. M117 Heating {nozzle_temperature_c}C"),
                    )
                    .changed();
                ui.label("End G-code (after shutdown)");
                let end_changed = ui
                    .add(
                        egui::TextEdit::multiline(&mut end_buf)
                            .code_editor()
                            .desired_rows(3)
                            .desired_width(f32::INFINITY)
                            .hint_text("e.g. M300 S440 P200"),
                    )
                    .changed();
                if start_changed || end_changed {
                    match job
                        .lifecycle
                        .set_custom_start_gcode(&start_buf, dialect)
                        .and_then(|()| job.lifecycle.set_custom_end_gcode(&end_buf, dialect))
                    {
                        Ok(()) => err_msg = None,
                        Err(e) => err_msg = Some(e.message),
                    }
                }
                if let Some(err) = &err_msg {
                    ui.colored_label(ui.visuals().error_fg_color, err);
                }
                if (start_count > 0 || end_count > 0 || !start_buf.is_empty() || !end_buf.is_empty())
                    && ui.small_button("Clear custom G-code").clicked()
                {
                    start_buf.clear();
                    end_buf.clear();
                    let _ = job.lifecycle.set_custom_start_gcode("", dialect);
                    let _ = job.lifecycle.set_custom_end_gcode("", dialect);
                    err_msg = None;
                }
                ui.data_mut(|d| {
                    d.insert_temp(start_id, start_buf);
                    d.insert_temp(end_id, end_buf);
                    if let Some(err) = err_msg {
                        d.insert_temp(err_id, err);
                    } else {
                        d.remove::<String>(err_id);
                    }
                });
                ui.weak("Printable ASCII only. Placeholders: {bed_temperature_c}, {nozzle_temperature_c}. Emitted verbatim and independently verified.");
            });
    }
    let infill_label = match intent.recipe.sparse_infill {
        SparseInfillPolicy::Fine => "Rectilinear",
        SparseInfillPolicy::Grid => "Grid",
        SparseInfillPolicy::Gyroid => "Gyroid",
        SparseInfillPolicy::CrossHatch => "CrossHatch",
        SparseInfillPolicy::Lightning => "Lightning",
        SparseInfillPolicy::WebRoof { .. } => "Cathedral",
        SparseInfillPolicy::CombineEligible { .. } => "Rectilinear · combined",
    };
    egui::CollapsingHeader::new(format!("Infill · {infill_label}"))
        .id_salt("infill-bands")
        .show(ui, |ui| {
            let mut pattern = match intent.recipe.sparse_infill {
                SparseInfillPolicy::Grid => 1,
                SparseInfillPolicy::WebRoof { .. } => 2,
                SparseInfillPolicy::Gyroid => 3,
                SparseInfillPolicy::CrossHatch => 4,
                SparseInfillPolicy::Lightning => 5,
                _ => 0,
            };
            let original = pattern;
            egui::ComboBox::from_id_salt("infill-pattern")
                .selected_text(
                    [
                        "Rectilinear",
                        "Grid",
                        "Cathedral",
                        "Gyroid",
                        "CrossHatch",
                        "Lightning",
                    ][pattern],
                )
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut pattern, 4, "CrossHatch")
                        .on_hover_text("Non-crossing diagonal infill alternating 45° / 135° across courses with quarter-pitch Z stagger.");
                    ui.selectable_value(&mut pattern, 5, "Lightning")
                        .on_hover_text("Roof-localized non-crossing sparse support grown inward from walls beneath top skins; deep cores remain hollow.");
                    ui.selectable_value(&mut pattern, 0, "Rectilinear");
                    ui.selectable_value(&mut pattern, 1, "Grid")
                        .on_hover_text("Two perpendicular line families in every fine interval. Single tool; process regions and finishes are currently excluded.");
                    ui.selectable_value(&mut pattern, 3, "Gyroid")
                        .on_hover_text("Curved periodic infill. Density sets nominal material spacing; clipped roads and roof construction determine actual material. Single tool; no finishes or process modifiers.");
                    ui.selectable_value(&mut pattern, 2, "Cathedral")
                        .on_hover_text("Rooms with two-bead walls that stack through the part, each printed as one closed loop, and roof teeth grown from the walls under every roof. Density sets room size; roof support adds material only where a roof needs it. Single tool; no finishes or process modifiers.");
                });
            if pattern != original {
                select_infill(&mut intent.recipe, match pattern {
                    1 => SparseInfillPolicy::Grid,
                    2 => SparseInfillPolicy::web_roof(),
                    3 => SparseInfillPolicy::Gyroid,
                    4 => SparseInfillPolicy::CrossHatch,
                    5 => SparseInfillPolicy::Lightning,
                    _ => SparseInfillPolicy::Fine,
                });
            }
            if pattern == 2 {
                let automatic_spacing = intent.recipe.automatic_web_roof_spacing_mm();
                if let SparseInfillPolicy::WebRoof { roof_spacing_mm } = &mut intent.recipe.sparse_infill {
                    let mut automatic = roof_spacing_mm.is_none();
                    if ui.checkbox(&mut automatic, "Automatic roof spacing")
                        .on_hover_text("Uses 75% of the captured bridge-span limit. A tighter override adds roof contacts and material; actual support is verified independently.")
                        .changed() {
                        *roof_spacing_mm = if automatic { None } else { Some(automatic_spacing) };
                    }
                    let mut resolved = roof_spacing_mm.unwrap_or(automatic_spacing);
                    if ui.add_enabled_ui(!automatic, |ui| ui::number(ui, "Roof spacing (mm)", &mut resolved, 0.1)).inner.changed() {
                        *roof_spacing_mm = Some(resolved);
                    }
                }
            }
            if pattern == 0 {
                let mut combine = matches!(intent.recipe.sparse_infill, SparseInfillPolicy::CombineEligible { .. });
                if ui.checkbox(&mut combine, "Combine sparse bands").changed() {
                    intent.recipe.sparse_infill = if combine {
                        SparseInfillPolicy::CombineEligible { max_height_mm: 0.0 }
                    } else { SparseInfillPolicy::Fine };
                }
                if let SparseInfillPolicy::CombineEligible { max_height_mm } = &mut intent.recipe.sparse_infill {
                    ui::number(ui, "Maximum height (mm)", max_height_mm, 0.01);
                }
            }
        });
    ui.add_enabled_ui(intent.material_profile.is_none(), |ui| {
        ui.push_id("recipe-process", |ui| {
            process_fields(ui, &mut intent.recipe.process)
        });
    });
    egui::CollapsingHeader::new(format!(
        "Supports · {}",
        if matches!(intent.recipe.supports, SupportPolicy::Disabled) {
            "Off"
        } else {
            "Automatic"
        }
    ))
    .id_salt("support-policy")
    .show(ui, |ui| {
        let mut enabled = matches!(intent.recipe.supports, SupportPolicy::Breakaway { .. });
        let automatic = intent.automatic_support_policy();
        let response = ui.add_enabled(
            automatic.is_ok() || enabled,
            egui::Checkbox::new(&mut enabled, "Automatic supports"),
        );
        if let Err(error) = &automatic {
            response.clone().on_hover_text(error.to_string());
        }
        if response.changed() {
            intent.recipe.supports = if enabled {
                automatic.expect("enabled automatic support construction was resolved")
            } else {
                SupportPolicy::Disabled
            };
        }
        let ams_interface_family = match &intent.printer.workflow {
            JobWorkflow::CompleteMarlin { job } => job.bambu_ams().and_then(|ams| {
                let slot = ams.support_interface_slot.or(ams.support_slot)?;
                ams.slots.get(usize::from(slot)).map(|s| s.polymer_family.clone())
            }),
            _ => None,
        };
        if let SupportPolicy::Breakaway {
            density,
            xy_clearance_mm,
            z_gap_mm,
            interface_thickness_mm,
            build_plate_only,
            overhang_threshold_deg,
        } = &mut intent.recipe.supports
        {
            if let Some(family) = ams_interface_family {
                ui.weak(format!("Interface · Bambu AMS ({family})"));
            } else {
                ui.weak("Body and interface · Same material");
            }
            ui.checkbox(build_plate_only, "On build plate only")
                .on_hover_text(
                    "Restrict support roots strictly to the build plate (never root on top of lower part faces)",
                );
            ui.horizontal(|ui| {
                ui.label("Overhang threshold");
                ui.add(
                    egui::DragValue::new(overhang_threshold_deg)
                        .speed(1.0)
                        .range(15.0..=80.0)
                        .fixed_decimals(0)
                        .suffix("°"),
                )
                .on_hover_text(
                    "Overhang angle measured from vertical (default 45°; higher tolerates steeper slopes with less support)",
                );
            });
            ui.collapsing("Custom support geometry", |ui| {
                ui::percent(ui, "Body density (%)", density);
                for (label, value) in [
                    ("XY clearance (mm)", xy_clearance_mm),
                    ("Contact gap (mm)", z_gap_mm),
                    ("Interface thickness (mm)", interface_thickness_mm),
                ] {
                    ui::number(ui, label, value, 0.01);
                }
            });
        }
    });
    egui::CollapsingHeader::new("Hatch directions")
        .id_salt("hatch-directions")
        .show(ui, |ui| {
            for (label, value) in [
                (
                    if matches!(
                        intent.recipe.sparse_infill,
                        SparseInfillPolicy::Grid
                            | SparseInfillPolicy::Gyroid
                            | SparseInfillPolicy::CrossHatch
                            | SparseInfillPolicy::Lightning
                            | SparseInfillPolicy::WebRoof { .. }
                    ) {
                        "Solid / bottom hatch"
                    } else {
                        "Interior hatch"
                    },
                    &mut intent.recipe.rectilinear_axis,
                ),
                ("Top skin hatch", &mut intent.recipe.top_skin_axis),
            ] {
                egui::ComboBox::from_id_salt(label)
                    .selected_text(format!("{label}: {value:?}"))
                    .show_ui(ui, |ui| {
                        for variant in [
                            RectilinearAxisPolicy::X,
                            RectilinearAxisPolicy::Y,
                            RectilinearAxisPolicy::AlternatingXY,
                            RectilinearAxisPolicy::AlternatingYX,
                        ] {
                            ui.selectable_value(value, variant, format!("{variant:?}"));
                        }
                    });
            }
        });
    let top_summary = if intent.recipe.top_surface.ironing.is_some() {
        "Ironing on"
    } else if intent.recipe.top_surface.monotonic {
        "Monotonic"
    } else {
        "Standard"
    };
    egui::CollapsingHeader::new(format!("Top surface & sheen · {top_summary}"))
        .id_salt("top-surface-policy")
        .show(ui, |ui| {
            let ts = &mut intent.recipe.top_surface;
            ui.checkbox(&mut ts.monotonic, "Monotonic top skin order")
                .on_hover_text(
                    "Orders top skin rows monotonically so sheen stays uniform around holes.",
                );
            ui.checkbox(&mut ts.one_wall_top, "One wall on exposed top layers")
                .on_hover_text("Reduces terminal top layers to a single perimeter wall.");
            ui.checkbox(&mut ts.uniform_outer_sheen, "Uniform outer sheen")
                .on_hover_text(
                    "Caps outer-wall speed to keep surface gloss consistent across stepped layers.",
                );
            let mut ironing_on = ts.ironing.is_some();
            if ui
                .checkbox(&mut ironing_on, "Nozzle ironing (45° micro-flow pass)")
                .changed()
            {
                ts.ironing = ironing_on.then(IroningPolicy::default);
            }
            if let Some(ironing) = &mut ts.ironing {
                ui::number(
                    ui,
                    "Ironing flow fraction",
                    &mut ironing.flow_fraction,
                    0.01,
                );
                ui::number(ui, "Ironing speed (mm/s)", &mut ironing.speed_mm_s, 1.0);
                ui::number(ui, "Ironing spacing (mm)", &mut ironing.spacing_mm, 0.01);
            }
        });
    let adhesion_summary = match (&intent.recipe.brim, &intent.recipe.skirt) {
        (Some(b), _) => match b.placement {
            BrimPlacement::AutoCorners => "Mouse ears",
            BrimPlacement::NarrowTall => "Auto brim",
            BrimPlacement::Always => "Full brim",
        },
        (None, Some(_)) => "Skirt",
        (None, None) => "None",
    };
    egui::CollapsingHeader::new(format!("Bed adhesion · {adhesion_summary}"))
        .id_salt("bed-adhesion-policy")
        .show(ui, |ui| {
            let mut brim_on = intent.recipe.brim.is_some();
            if ui.checkbox(&mut brim_on, "Brim / mouse ears").changed() {
                intent.recipe.brim = brim_on.then_some(BrimPolicy {
                    width_mm: 5.0,
                    separation_mm: 0.1,
                    placement: BrimPlacement::AutoCorners,
                });
            }
            if let Some(brim) = &mut intent.recipe.brim {
                let placement_label = |p: BrimPlacement| match p {
                    BrimPlacement::AutoCorners => "Mouse ears (sharp corners)",
                    BrimPlacement::NarrowTall => "Auto (narrow/tall parts)",
                    BrimPlacement::Always => "Full brim (always)",
                };
                egui::ComboBox::from_id_salt("brim-placement")
                    .selected_text(placement_label(brim.placement))
                    .show_ui(ui, |ui| {
                        for variant in [
                            BrimPlacement::AutoCorners,
                            BrimPlacement::NarrowTall,
                            BrimPlacement::Always,
                        ] {
                            ui.selectable_value(
                                &mut brim.placement,
                                variant,
                                placement_label(variant),
                            );
                        }
                    });
                ui::number(ui, "Brim width (mm)", &mut brim.width_mm, 0.5);
                ui::number(ui, "Brim separation (mm)", &mut brim.separation_mm, 0.02);
            }
            let mut skirt_on = intent.recipe.skirt.is_some();
            if ui.checkbox(&mut skirt_on, "Skirt").changed() {
                intent.recipe.skirt = skirt_on.then_some(SkirtPolicy {
                    loops: 2,
                    distance_mm: 3.0,
                    minimum_length_mm: 20.0,
                });
            }
            if let Some(skirt) = &mut intent.recipe.skirt {
                ui::number(ui, "Skirt loops", &mut skirt.loops, 1.0);
                ui::number(ui, "Skirt distance (mm)", &mut skirt.distance_mm, 0.5);
                ui::number(
                    ui,
                    "Skirt min length (mm)",
                    &mut skirt.minimum_length_mm,
                    1.0,
                );
            }
        });
    let comp = &intent.recipe.compensation;
    let comp_active = comp.elephant_foot_mm > 0.0
        || comp.hole_compensation_mm.abs() > 0.0
        || (comp.xy_scale_factor - 1.0).abs() > 1e-6
        || (comp.z_scale_factor - 1.0).abs() > 1e-6;
    egui::CollapsingHeader::new(format!(
        "Dimensional compensation · {}",
        if comp_active { "Active" } else { "Default" }
    ))
    .id_salt("dimensional-compensation")
    .show(ui, |ui| {
        let c = &mut intent.recipe.compensation;
        ui::number(
            ui,
            "Elephant's foot inset (mm)",
            &mut c.elephant_foot_mm,
            0.01,
        );
        ui::number(
            ui,
            "Hole radial compensation (mm)",
            &mut c.hole_compensation_mm,
            0.01,
        );
        ui::number(
            ui,
            "Max compensated hole Ø (mm)",
            &mut c.small_hole_max_diameter_mm,
            0.5,
        );
        ui::number(ui, "XY shrinkage scale", &mut c.xy_scale_factor, 0.0005);
        ui::number(ui, "Z shrinkage scale", &mut c.z_scale_factor, 0.0005);
    });
}

pub(super) fn seam_fields(ui: &mut egui::Ui, intent: &mut ManufacturingIntent) {
    egui::CollapsingHeader::new(format!(
        "Wall starts · {}",
        ui::seam_summary(&intent.recipe.seam_policy)
    ))
    .id_salt("seam-policy")
    .show(ui, |ui| {
        ui::seam_policy_fields(ui, &mut intent.recipe.seam_policy);
        ui.separator();
        let mut scarf_on = matches!(
            intent.recipe.scarf_seam,
            ScarfSeamPolicy::SmoothContours { .. }
        );
        if ui
            .checkbox(&mut scarf_on, "Scarf seam on smooth contours")
            .on_hover_text("Gradual Z-ramp and complementary flow over closed smooth outer walls.")
            .changed()
        {
            intent.recipe.scarf_seam = if scarf_on {
                ScarfSeamPolicy::SmoothContours {
                    length_mm: 10.0,
                    start_height_fraction: 0.10,
                }
            } else {
                ScarfSeamPolicy::Disabled
            };
        }
        if let ScarfSeamPolicy::SmoothContours {
            length_mm,
            start_height_fraction,
        } = &mut intent.recipe.scarf_seam
        {
            ui::number(ui, "Scarf length (mm)", length_mm, 0.5);
            ui::number(ui, "Start height fraction", start_height_fraction, 0.02);
        }
    });
}

/// Shared controls for explicit recipe policy or one captured profile override.
pub(super) fn process_fields(ui: &mut egui::Ui, p: &mut ProcessPolicy) {
    egui::CollapsingHeader::new(format!(
        "Cooling and bridges · {} PWM",
        p.fan_after_first_layers
    ))
    .id_salt("cooling-bridges")
    .show(ui, |ui| {
        for (label, value) in [
            ("First layer speed factor", &mut p.first_layer_speed_factor),
            ("First layer flow factor", &mut p.first_layer_flow_factor),
            ("Bridge speed factor", &mut p.bridge_speed_factor),
            ("Bridge flow factor", &mut p.bridge_flow_factor),
            ("Maximum bridge span (mm)", &mut p.max_bridge_span_mm),
        ] {
            ui::number(ui, label, value, 0.01);
        }
        for (label, value) in [
            ("First-layer fan PWM", &mut p.fan_first_layers),
            ("Later-layer fan PWM", &mut p.fan_after_first_layers),
            ("Bridge fan PWM", &mut p.bridge_fan_pwm),
            ("Short-layer fan PWM", &mut p.fan_short_layer_pwm),
        ] {
            ui::number(ui, label, value, 1.0);
        }
        ui::number(ui, "Fan ramp layers", &mut p.fan_ramp_layers, 1.0);
        ui::number(ui, "Minimum layer time (s)", &mut p.minimum_layer_time_s, 0.5);
        ui::number(ui, "Minimum print speed (mm/s)", &mut p.minimum_print_speed_mm_s, 1.0);
        ui::number(ui, "Short-layer fan time (s)", &mut p.fan_short_layer_time_s, 0.5);
        ui.checkbox(&mut p.avoid_crossing_walls, "Avoid crossing outer walls")
            .on_hover_text("Routes same-layer travels through interior corridors when a direct move would cross an exposed outer wall.");
    });
    egui::CollapsingHeader::new(format!(
        "Retraction · {}",
        if matches!(p.retraction, RetractionPolicy::Disabled) {
            "Off"
        } else {
            "On"
        }
    ))
    .id_salt("retraction-policy")
    .show(ui, |ui| {
        let mut enabled = matches!(p.retraction, RetractionPolicy::Enabled { .. });
        if ui
            .checkbox(&mut enabled, "External absolute-E retraction")
            .changed()
        {
            p.retraction = if enabled {
                RetractionPolicy::Enabled {
                    distance_mm: 0.8,
                    speed_mm_s: 35.0,
                    minimum_travel_mm: 1.0,
                    z_hop_mm: 0.0,
                    wipe_distance_mm: 0.0,
                    z_hop_style: ZHopStyle::Vertical,
                }
            } else {
                RetractionPolicy::Disabled
            };
        }
        if let RetractionPolicy::Enabled {
            distance_mm,
            speed_mm_s,
            minimum_travel_mm,
            z_hop_mm,
            wipe_distance_mm,
            z_hop_style,
        } = &mut p.retraction
        {
            for (label, value) in [
                ("Withdrawn filament (mm)", distance_mm),
                ("Feeder speed (mm/s)", speed_mm_s),
                ("Minimum travel (mm)", minimum_travel_mm),
                ("Z hop (mm)", z_hop_mm),
                ("Wipe while retracting (mm)", wipe_distance_mm),
            ] {
                ui::number(ui, label, value, 0.01);
            }
            ui.horizontal(|ui| {
                ui.label("Z hop style");
                ui.radio_value(z_hop_style, ZHopStyle::Vertical, "Vertical");
                ui.radio_value(z_hop_style, ZHopStyle::Sloped, "Sloped");
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cathedral_selection_never_changes_density_and_out_of_range_is_refused() {
        let mut original: ManufacturingIntent = serde_json::from_str(include_str!(
            "../../../../fixtures/manufacturing/complete-sparse.intent.json"
        ))
        .unwrap();
        original.recipe.supports = SupportPolicy::Disabled;
        for fraction in [0.0, 0.05, 0.08, 0.16, 0.8, 1.0] {
            let mut requested = original.clone();
            requested.recipe.infill_fraction = fraction;
            let mut expected = requested.clone();
            expected.recipe.sparse_infill = SparseInfillPolicy::web_roof();
            select_infill(&mut requested.recipe, SparseInfillPolicy::web_roof());
            assert_eq!(requested, expected);
            if fraction == 0.0 || fraction == 1.0 {
                let refusal = prepared(&requested).unwrap_err();
                assert!(
                    refusal.contains("Cathedral infill needs a density"),
                    "{refusal}"
                );
            } else {
                prepared(&requested).unwrap();
            }
            select_infill(&mut requested.recipe, SparseInfillPolicy::Grid);
            assert_eq!(
                requested.recipe.infill_fraction,
                expected.recipe.infill_fraction
            );
        }
    }

    #[test]
    fn cathedral_selection_preserves_authored_supports() {
        let mut requested: ManufacturingIntent = serde_json::from_str(include_str!(
            "../../../../fixtures/manufacturing/complete-sparse.intent.json"
        ))
        .unwrap();
        let supports = requested.recipe.supports.clone();
        assert!(!matches!(supports, SupportPolicy::Disabled));
        select_infill(&mut requested.recipe, SparseInfillPolicy::web_roof());
        assert_eq!(requested.recipe.supports, supports);
        prepared(&requested).unwrap();
    }

    #[test]
    fn applying_a_direction_preserves_every_other_declared_field() {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/manufacturing/complete-sparse.intent.json");
        let original = decode_intent(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(prepared(&original).unwrap(), original);
        let mut draft = original.clone();
        draft.recipe.seam_policy = SeamPolicy::PreferredBuildDirection { xy: [1e308, 1e308] };
        let result = prepared(&draft).unwrap();
        let SeamPolicy::PreferredBuildDirection { xy } = result.recipe.seam_policy else {
            panic!("direction lost");
        };
        assert!((xy[0] - 1.0 / 2f64.sqrt()).abs() < 1e-15);
        let mut restored = result.clone();
        restored.recipe.seam_policy = original.recipe.seam_policy;
        assert_eq!(restored, original);
        draft.recipe.seam_policy = SeamPolicy::PreferredBuildDirection { xy: [0.0, 0.0] };
        assert!(prepared(&draft).is_err());
        let mut edited = result.clone();
        edited.recipe.flow_multiplier = 0.95;
        let mut expected = result;
        expected.recipe.flow_multiplier = 0.95;
        assert_eq!(prepared(&edited).unwrap(), expected);
    }

    #[test]
    fn spreading_starts_commits_the_full_intent_without_hatch_edits() {
        let original: ManufacturingIntent = serde_json::from_str(include_str!(
            "../../../../fixtures/manufacturing/complete-sparse.intent.json"
        ))
        .unwrap();
        let mut draft = original.clone();
        draft.recipe.seam_policy = SeamPolicy::Distributed;
        draft.recipe.flow_multiplier = 0.96;
        let applied = prepared(&draft).unwrap();
        assert_eq!(applied, draft);
        let mut restored = applied;
        restored.recipe.seam_policy = original.recipe.seam_policy;
        restored.recipe.flow_multiplier = original.recipe.flow_multiplier;
        assert_eq!(restored, original);
    }
}
