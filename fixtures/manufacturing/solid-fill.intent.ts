// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

import type { ManufacturingIntent } from "../../packages/protocol/src/generated.ts";
import printer from "./software-cartesian.printer.ts";

const intent = {
  hardware: null,
  material_profile: null,
  printer,
  recipe: {
    id: "software-solid-fill",
    revision: "6",
    material_id: "nominal-software-filament",
    material_revision: "1",
    filament_diameter_mm: 1.75,
    layer_height_mm: 0.2,
    layer_height_policy: "protected_maximum",
    bead_width_mm: 0.45,
    perimeter_count: 2,
    infill_fraction: 1,
    sparse_infill: { kind: "fine" },
    top_skin_thickness_mm: 0.8,
    bottom_skin_thickness_mm: 0.8,
    print_speed_mm_s: 35,
    travel_speed_mm_s: 100,
    flow_multiplier: 1,
    process: {
      first_layer_speed_factor: 0.5,
      first_layer_flow_factor: 1,
      fan_first_layers: 0,
      fan_after_first_layers: 128,
      bridge_speed_factor: 0.6,
      bridge_flow_factor: 1,
      bridge_fan_pwm: 255,
      max_bridge_span_mm: 10,
      retraction: {
        kind: "enabled",
        distance_mm: 0.8,
        speed_mm_s: 25,
        minimum_travel_mm: 2,
        z_hop_mm: 0.2,
        wipe_distance_mm: 0,
        z_hop_style: "vertical",
      },
      minimum_layer_time_s: 0,
      minimum_print_speed_mm_s: 10,
      fan_short_layer_time_s: 0,
      fan_short_layer_pwm: 255,
      fan_ramp_layers: 0,
      avoid_crossing_walls: false,
    },
    supports: { kind: "disabled" },
    seam_policy: { kind: "nearest" },
    rectilinear_axis: "alternating_xy",
    top_skin_axis: "alternating_xy",
    role_speeds: null,
    first_layer_height_mm: null,
    skirt: null,
    brim: null,
    road_tolerances: { surface_mm: 0.01, structure_mm: 0.05, sparse_mm: 0.1, support_mm: 0.2 },
    priority: "balanced",
    wall_order: "auto",
    role_accelerations: null,
    top_surface: {
      monotonic: false,
      one_wall_top: false,
      ironing: null,
      uniform_outer_sheen: false,
    },
    scarf_seam: { kind: "disabled" },
    compensation: {
      elephant_foot_mm: 0,
      hole_compensation_mm: 0,
      small_hole_max_diameter_mm: 12,
      xy_scale_factor: 1,
      z_scale_factor: 1,
    },
    face_rules: [],
  },
} satisfies ManufacturingIntent;

export default intent;
