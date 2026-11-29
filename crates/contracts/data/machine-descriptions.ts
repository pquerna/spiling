// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0
// Trusted authoring data; the engine consumes only the generated inert JSON.
//
// Machine facts, layered: a setup inherits from its family/generic parent and
// overrides what its manufacturer publishes. Family defaults are sized for
// modern printers so a default limit is never the reason a job refuses or is
// throttled when the real printer could do it. Each limit records its source:
// a published specification URL or the declaring family. Unpublished values
// inherit the family default rather than an aggregator's guess.
import type {
  FactSource,
  MachineCatalog,
  MachineLayer,
  MachineLimit,
  SourcedLimit,
} from "../../../packages/protocol/src/generated.ts";

type Values = Partial<Record<MachineLimit, number>>;
const sourced = (values: Values, source: FactSource): SourcedLimit[] =>
  Object.entries(values).map(([key, value]) => ({
    key: key as MachineLimit,
    value: value as number,
    source,
  }));
const family = (id: string, values: Values): SourcedLimit[] =>
  sourced(values, { kind: "family_default", family: id });
const published = (reference: string, values: Values): SourcedLimit[] =>
  sourced(values, { kind: "published", reference });
const layer = (l: Partial<MachineLayer> & Pick<MachineLayer, "id" | "limits">): MachineLayer => ({
  parent: null,
  firmware: null,
  kinematics: null,
  levelling: null,
  heated_bed: null,
  arc_moves: null,
  extruder_drive: null,
  printer_model: null,
  delivery: null,
  bed_exclusions: null,
  enclosed_chamber: null,
  chamber_heater_max_c: null,
  auxiliary_part_fan: null,
  chamber_exhaust_fan: null,
  firmware_auto_pressure_advance: null,
  ...l,
});

// Root of every FFF description. Deposition ratios: widths 0.75–1.875 × nozzle
// (0.30–0.75 mm at 0.4 mm), heights up to 0.75 × nozzle. Role speeds are
// sized for a modern direct-drive machine (Orca/Bambu-class defaults); the
// volumetric flow ceiling (machine and material) slows any role that would
// exceed it, so a high role speed is never the reason a job refuses.
const fff = layer({
  id: "generic.fff",
  heated_bed: true,
  arc_moves: true,
  extruder_drive: "direct_drive",
  levelling: "probe_mesh",
  enclosed_chamber: false,
  chamber_heater_max_c: 0,
  auxiliary_part_fan: false,
  chamber_exhaust_fan: false,
  firmware_auto_pressure_advance: false,
  limits: family("generic.fff", {
    bed_x_mm: 350,
    bed_y_mm: 350,
    max_z_mm: 350,
    nozzle_diameter_mm: 0.4,
    filament_diameter_mm: 1.75,
    max_print_feed_mm_s: 600,
    max_travel_feed_mm_s: 800,
    max_acceleration_mm_s2: 20000,
    max_volumetric_flow_mm3_s: 32,
    max_nozzle_temperature_c: 300,
    min_extrusion_temperature_c: 170,
    max_bed_temperature_c: 120,
    min_bead_width_per_nozzle: 0.75,
    max_bead_width_per_nozzle: 1.875,
    max_bead_height_per_nozzle: 0.75,
    xy_resolution_mm: 0.0125,
    z_resolution_mm: 0.0025,
    toolhead_radius_mm: 10,
    toolhead_height_mm: 25,
    first_layer_speed_mm_s: 50,
    first_layer_infill_speed_mm_s: 100,
    outer_wall_speed_mm_s: 200,
    inner_wall_speed_mm_s: 300,
    sparse_infill_speed_mm_s: 300,
    solid_infill_speed_mm_s: 250,
    top_skin_speed_mm_s: 200,
    support_speed_mm_s: 150,
    bridge_speed_mm_s: 50,
  }),
});
const klipper = layer({
  id: "generic.klipper-cartesian",
  parent: fff.id,
  firmware: "klipper",
  kinematics: "core_xy",
  // Klipper interpolates G2/G3 only with an optional [gcode_arcs] section.
  arc_moves: false,
  limits: [],
});
// A classic Marlin bed-slinger: Bowden extruder (Ender-3 class).
const marlin = layer({
  id: "generic.marlin-bedslinger",
  parent: fff.id,
  firmware: "marlin2",
  kinematics: "bed_slinger",
  extruder_drive: "bowden",
  limits: family("generic.marlin-bedslinger", { bed_x_mm: 300, bed_y_mm: 300, max_z_mm: 300 }),
});
const mk4sUrl = "https://www.prusa3d.com/product/original-prusa-mk4s-3d-printer-5/";
const prusaBundle = (section: string) =>
  `PrusaSlicer 2.9.4 resources/profiles/PrusaResearch.ini ${section}`;
const mk4s = layer({
  id: "prusa.mk4s",
  parent: fff.id,
  firmware: "prusa_buddy",
  kinematics: "bed_slinger",
  // Checked by the firmware's M862.3 (PrusaSlicer printer_model).
  printer_model: "MK4S",
  // Firmware motion limits and role speeds as Prusa publishes them in
  // PrusaSlicer's bundled profile; volumetric flow inherits the family.
  limits: [
    ...published(mk4sUrl, {
      bed_x_mm: 250,
      bed_y_mm: 210,
      max_z_mm: 220,
      nozzle_diameter_mm: 0.4,
      filament_diameter_mm: 1.75,
      max_nozzle_temperature_c: 290,
      max_bed_temperature_c: 120,
    }),
    ...published(prusaBundle("[printer:Original Prusa MK4S 0.4 nozzle]"), {
      max_print_feed_mm_s: 300,
      max_travel_feed_mm_s: 300,
      max_acceleration_mm_s2: 4000,
    }),
    ...published(prusaBundle("[print:0.20mm SPEED @MK4S 0.4]"), {
      first_layer_speed_mm_s: 40,
      first_layer_infill_speed_mm_s: 100,
      outer_wall_speed_mm_s: 170,
      inner_wall_speed_mm_s: 170,
      sparse_infill_speed_mm_s: 200,
      solid_infill_speed_mm_s: 200,
      top_skin_speed_mm_s: 100,
      support_speed_mm_s: 120,
      bridge_speed_mm_s: 50,
    }),
  ],
});
// bambulab.com tech-spec tables, as reproduced by an authorised reseller.
const a1Url = "https://bambulab.com/en/a1/tech-specs (via crcibernetica.com/bambu-lab-a1)";
// Package identities as Bambu Studio 02.09.01.70 declares them: `model_id`
// and `printer_model` in resources/profiles/BBL/machine/Bambu Lab A1*.json;
// both machines ship with the Textured PEI plate (bambulab.com tech specs).
const a1 = layer({
  id: "bambulab.a1",
  parent: fff.id,
  firmware: "bambu_lab",
  kinematics: "bed_slinger",
  firmware_auto_pressure_advance: true,
  delivery: {
    kind: "bambu_gcode3mf",
    printer_model_id: "N2S",
    printer_model: "Bambu Lab A1",
    plate: "textured_pei_plate",
    series: "a1",
  },
  limits: [
    ...published(a1Url, {
      bed_x_mm: 256,
      bed_y_mm: 256,
      max_z_mm: 256,
      nozzle_diameter_mm: 0.4,
      filament_diameter_mm: 1.75,
      max_print_feed_mm_s: 500,
      max_travel_feed_mm_s: 500,
      max_acceleration_mm_s2: 10000,
      max_nozzle_temperature_c: 300,
      max_bed_temperature_c: 100,
    }),
    ...published("https://wiki.bambulab.com/en/knowledge-sharing/volumetric-speed", {
      max_volumetric_flow_mm3_s: 28,
    }),
  ],
});
const a1MiniUrl =
  "https://bambulab.com/en/a1-mini/tech-specs (via crcibernetica.com/bambu-lab-a1-mini)";
const a1Mini = layer({
  id: "bambulab.a1-mini",
  parent: fff.id,
  firmware: "bambu_lab",
  kinematics: "bed_slinger",
  firmware_auto_pressure_advance: true,
  delivery: {
    kind: "bambu_gcode3mf",
    printer_model_id: "N1",
    printer_model: "Bambu Lab A1 mini",
    plate: "textured_pei_plate",
    series: "a1",
  },
  limits: published(a1MiniUrl, {
    bed_x_mm: 180,
    bed_y_mm: 180,
    max_z_mm: 180,
    nozzle_diameter_mm: 0.4,
    max_print_feed_mm_s: 500,
    max_travel_feed_mm_s: 500,
    max_acceleration_mm_s2: 10000,
    max_nozzle_temperature_c: 300,
    max_bed_temperature_c: 80,
  }),
});
// Bambu Lab P1 and X1 series: one CoreXY family sharing the bed, the
// front-left no-print region and the slicer's printable height, as Bambu
// Studio 02.09.01.70 declares them for every P1P/P1S/X1/X1C/X1E 0.4 nozzle
// machine (`printable_area` 0..256 square, `bed_exclude_area` 0x0..18x28,
// `printable_height` 250, `machine_max_speed_x` 500,
// `machine_max_acceleration_extruding` 20000). The excluded corner is where
// the toolhead reaches the filament cutter, so no material may stand there.
const bambuProfile = (machine: string) =>
  `Bambu Studio 02.09.01.70 resources/profiles/BBL/machine/${machine} (flattened)`;
const bambuP1X1 = layer({
  id: "bambulab.p1-x1",
  parent: fff.id,
  firmware: "bambu_lab",
  kinematics: "core_xy",
  bed_exclusions: [
    {
      exclusion: {
        id: "cutter-corner",
        min_xy_mm: [0, 0],
        max_xy_mm: [18, 28],
        max_material_z_mm: 0,
      },
      source: { kind: "published", reference: bambuProfile("Bambu Lab X1 Carbon 0.4 nozzle.json") },
    },
  ],
  limits: published(bambuProfile("Bambu Lab X1 Carbon 0.4 nozzle.json"), {
    bed_x_mm: 256,
    bed_y_mm: 256,
    max_z_mm: 250,
    nozzle_diameter_mm: 0.4,
    filament_diameter_mm: 1.75,
    max_print_feed_mm_s: 500,
    max_travel_feed_mm_s: 500,
    max_acceleration_mm_s2: 20000,
  }),
});
// Package identities: `model_id` in resources/profiles/BBL/machine/<model>.json.
const bambuDelivery = (printer_model_id: string, printer_model: string) => ({
  kind: "bambu_gcode3mf" as const,
  printer_model_id,
  printer_model,
  plate: "textured_pei_plate" as const,
  series: "p1_x1" as const,
});
// Hotend and heatbed maxima from Bambu's store/spec pages; the X1 bed is the
// 220 V rating (the 110 V machine reaches 120 °C).
const p1sUrl = "https://us.store.bambulab.com/products/p1s (tech specs)";
const p1pUrl = "https://public-cdn.bambulab.com/store/bambulab-P1P-tech-specs.pdf";
const x1cUrl = "https://public-cdn.bambulab.com/store/bambulab-X1-carbon-tech-specs.pdf";
const x1eUrl = "https://cdn1.bambulab.com/x1e/spec/X1E%20Spec(EN).pdf";
const p1s = layer({
  id: "bambulab.p1s",
  parent: bambuP1X1.id,
  enclosed_chamber: true,
  auxiliary_part_fan: true,
  chamber_exhaust_fan: true,
  delivery: bambuDelivery("C12", "Bambu Lab P1S"),
  limits: published(p1sUrl, { max_nozzle_temperature_c: 300, max_bed_temperature_c: 100 }),
});
const p1p = layer({
  id: "bambulab.p1p",
  parent: bambuP1X1.id,
  delivery: bambuDelivery("C11", "Bambu Lab P1P"),
  limits: published(p1pUrl, { max_nozzle_temperature_c: 300, max_bed_temperature_c: 100 }),
});
const x1c = layer({
  id: "bambulab.x1c",
  parent: bambuP1X1.id,
  enclosed_chamber: true,
  auxiliary_part_fan: true,
  chamber_exhaust_fan: true,
  firmware_auto_pressure_advance: true,
  delivery: bambuDelivery("BL-P001", "Bambu Lab X1 Carbon"),
  limits: published(x1cUrl, { max_nozzle_temperature_c: 300, max_bed_temperature_c: 110 }),
});
const x1e = layer({
  id: "bambulab.x1e",
  parent: bambuP1X1.id,
  enclosed_chamber: true,
  chamber_heater_max_c: 60,
  auxiliary_part_fan: true,
  chamber_exhaust_fan: true,
  firmware_auto_pressure_advance: true,
  delivery: bambuDelivery("C13", "Bambu Lab X1E"),
  limits: published(x1eUrl, { max_nozzle_temperature_c: 320, max_bed_temperature_c: 110 }),
});
const enderUrl = "https://www.creality.com/support/creality-ender-3-v3-se";
// Direct-drive "Sprite" extruder, unlike the Bowden family it inherits.
const ender = layer({
  id: "creality.ender-3-v3-se",
  parent: marlin.id,
  extruder_drive: "direct_drive",
  limits: [
    ...published("https://www.creality.com/products/creality-ender-3-v3-se", {
      bed_x_mm: 220,
      bed_y_mm: 220,
      max_z_mm: 250,
    }),
    ...published(enderUrl, {
      nozzle_diameter_mm: 0.4,
      max_print_feed_mm_s: 250,
      max_acceleration_mm_s2: 2500,
      max_nozzle_temperature_c: 260,
      max_bed_temperature_c: 100,
    }),
  ],
});

const coreOneUrl = "https://www.prusa3d.com/product/prusa-core-one/";
const coreOne = layer({
  id: "prusa.core-one",
  parent: fff.id,
  firmware: "prusa_buddy",
  kinematics: "core_xy",
  printer_model: "COREONE",
  enclosed_chamber: true,
  chamber_exhaust_fan: true,
  limits: [
    ...published(coreOneUrl, {
      bed_x_mm: 250,
      bed_y_mm: 220,
      max_z_mm: 270,
      nozzle_diameter_mm: 0.4,
      filament_diameter_mm: 1.75,
      max_nozzle_temperature_c: 290,
      max_bed_temperature_c: 120,
    }),
    ...published(prusaBundle("[printer:Original Prusa CORE One 0.4 nozzle]"), {
      max_print_feed_mm_s: 300,
      max_travel_feed_mm_s: 400,
      max_acceleration_mm_s2: 7000,
    }),
  ],
});

const voron24Url = "https://vorondesign.com/voron2.4";
const voronTridentUrl = "https://vorondesign.com/voron_trident";
const voron24_300 = layer({
  id: "voron.24-300",
  parent: klipper.id,
  enclosed_chamber: true,
  limits: published(voron24Url, {
    bed_x_mm: 300,
    bed_y_mm: 300,
    max_z_mm: 280,
    nozzle_diameter_mm: 0.4,
    filament_diameter_mm: 1.75,
    max_nozzle_temperature_c: 300,
    max_bed_temperature_c: 120,
  }),
});
const voron24_350 = layer({
  id: "voron.24-350",
  parent: klipper.id,
  enclosed_chamber: true,
  limits: published(voron24Url, {
    bed_x_mm: 350,
    bed_y_mm: 350,
    max_z_mm: 330,
    nozzle_diameter_mm: 0.4,
    filament_diameter_mm: 1.75,
    max_nozzle_temperature_c: 300,
    max_bed_temperature_c: 120,
  }),
});
const voronTrident300 = layer({
  id: "voron.trident-300",
  parent: klipper.id,
  enclosed_chamber: true,
  limits: published(voronTridentUrl, {
    bed_x_mm: 300,
    bed_y_mm: 300,
    max_z_mm: 250,
    nozzle_diameter_mm: 0.4,
    filament_diameter_mm: 1.75,
    max_nozzle_temperature_c: 300,
    max_bed_temperature_c: 120,
  }),
});

const nozzleVariant = (parent: MachineLayer, mm: number, suffix: string, reference: string) =>
  layer({
    id: `${parent.id}.${suffix}`,
    parent: parent.id,
    limits: published(reference, { nozzle_diameter_mm: mm }),
  });

const mk4s025 = nozzleVariant(mk4s, 0.25, "025", mk4sUrl);
const mk4s06 = nozzleVariant(mk4s, 0.6, "06", mk4sUrl);
const mk4s08 = nozzleVariant(mk4s, 0.8, "08", mk4sUrl);
const coreOne06 = nozzleVariant(coreOne, 0.6, "06", coreOneUrl);
const a106 = nozzleVariant(a1, 0.6, "06", a1Url);
const a108 = nozzleVariant(a1, 0.8, "08", a1Url);
const a1Mini06 = nozzleVariant(a1Mini, 0.6, "06", a1MiniUrl);
const p1s06 = nozzleVariant(p1s, 0.6, "06", p1sUrl);
const p1s08 = nozzleVariant(p1s, 0.8, "08", p1sUrl);
const x1c06 = nozzleVariant(x1c, 0.6, "06", x1cUrl);
const x1c08 = nozzleVariant(x1c, 0.8, "08", x1cUrl);
const voron24_300_06 = nozzleVariant(voron24_300, 0.6, "06", voron24Url);
const voron24_350_06 = nozzleVariant(voron24_350, 0.6, "06", voron24Url);
const voronTrident300_06 = nozzleVariant(voronTrident300, 0.6, "06", voronTridentUrl);

export default {
  layers: [
    fff,
    klipper,
    marlin,
    mk4s,
    mk4s025,
    mk4s06,
    mk4s08,
    coreOne,
    coreOne06,
    a1,
    a106,
    a108,
    a1Mini,
    a1Mini06,
    bambuP1X1,
    p1s,
    p1s06,
    p1s08,
    p1p,
    x1c,
    x1c06,
    x1c08,
    x1e,
    ender,
    voron24_300,
    voron24_300_06,
    voron24_350,
    voron24_350_06,
    voronTrident300,
    voronTrident300_06,
  ],
  setups: [
    { id: "prusa.mk4s.025", label: "Prusa MK4S · 0.25 mm", model: "prusa.mk4s", machine: mk4s025.id },
    { id: "prusa.mk4s.04", label: "Prusa MK4S · 0.4 mm", model: "prusa.mk4s", machine: mk4s.id },
    { id: "prusa.mk4s.06", label: "Prusa MK4S · 0.6 mm", model: "prusa.mk4s", machine: mk4s06.id },
    { id: "prusa.mk4s.08", label: "Prusa MK4S · 0.8 mm", model: "prusa.mk4s", machine: mk4s08.id },
    { id: "prusa.core-one.04", label: "Prusa CORE One · 0.4 mm", model: "prusa.core-one", machine: coreOne.id },
    { id: "prusa.core-one.06", label: "Prusa CORE One · 0.6 mm", model: "prusa.core-one", machine: coreOne06.id },
    { id: "bambulab.a1.04", label: "Bambu Lab A1 · 0.4 mm", model: "bambulab.a1", machine: a1.id },
    { id: "bambulab.a1.06", label: "Bambu Lab A1 · 0.6 mm", model: "bambulab.a1", machine: a106.id },
    { id: "bambulab.a1.08", label: "Bambu Lab A1 · 0.8 mm", model: "bambulab.a1", machine: a108.id },
    {
      id: "bambulab.a1-mini.04",
      label: "Bambu Lab A1 mini · 0.4 mm",
      model: "bambulab.a1-mini",
      machine: a1Mini.id,
    },
    {
      id: "bambulab.a1-mini.06",
      label: "Bambu Lab A1 mini · 0.6 mm",
      model: "bambulab.a1-mini",
      machine: a1Mini06.id,
    },
    {
      id: "bambulab.p1s.04",
      label: "Bambu Lab P1S · 0.4 mm",
      model: "bambulab.p1s",
      machine: p1s.id,
    },
    {
      id: "bambulab.p1s.06",
      label: "Bambu Lab P1S · 0.6 mm",
      model: "bambulab.p1s",
      machine: p1s06.id,
    },
    {
      id: "bambulab.p1s.08",
      label: "Bambu Lab P1S · 0.8 mm",
      model: "bambulab.p1s",
      machine: p1s08.id,
    },
    {
      id: "bambulab.p1p.04",
      label: "Bambu Lab P1P · 0.4 mm",
      model: "bambulab.p1p",
      machine: p1p.id,
    },
    {
      id: "bambulab.x1c.04",
      label: "Bambu Lab X1 Carbon · 0.4 mm",
      model: "bambulab.x1c",
      machine: x1c.id,
    },
    {
      id: "bambulab.x1c.06",
      label: "Bambu Lab X1 Carbon · 0.6 mm",
      model: "bambulab.x1c",
      machine: x1c06.id,
    },
    {
      id: "bambulab.x1c.08",
      label: "Bambu Lab X1 Carbon · 0.8 mm",
      model: "bambulab.x1c",
      machine: x1c08.id,
    },
    {
      id: "bambulab.x1e.04",
      label: "Bambu Lab X1E · 0.4 mm",
      model: "bambulab.x1e",
      machine: x1e.id,
    },
    {
      id: "creality.ender-3-v3-se.04",
      label: "Creality Ender-3 V3 SE · 0.4 mm",
      model: "creality.ender-3-v3-se",
      machine: ender.id,
    },
    {
      id: "voron.24-300.04",
      label: "Voron 2.4 300 · 0.4 mm",
      model: "voron.24-300",
      machine: voron24_300.id,
    },
    {
      id: "voron.24-300.06",
      label: "Voron 2.4 300 · 0.6 mm",
      model: "voron.24-300",
      machine: voron24_300_06.id,
    },
    {
      id: "voron.24-350.04",
      label: "Voron 2.4 350 · 0.4 mm",
      model: "voron.24-350",
      machine: voron24_350.id,
    },
    {
      id: "voron.24-350.06",
      label: "Voron 2.4 350 · 0.6 mm",
      model: "voron.24-350",
      machine: voron24_350_06.id,
    },
    {
      id: "voron.trident-300.04",
      label: "Voron Trident 300 · 0.4 mm",
      model: "voron.trident-300",
      machine: voronTrident300.id,
    },
    {
      id: "voron.trident-300.06",
      label: "Voron Trident 300 · 0.6 mm",
      model: "voron.trident-300",
      machine: voronTrident300_06.id,
    },
    {
      id: "generic.klipper-cartesian.04",
      label: "Generic Klipper Cartesian · 0.4 mm",
      model: "generic.klipper-cartesian",
      machine: klipper.id,
    },
    {
      id: "generic.marlin-bedslinger.04",
      label: "Generic Marlin bed-slinger · 0.4 mm",
      model: "generic.marlin-bedslinger",
      machine: marlin.id,
    },
  ],
} satisfies MachineCatalog;
