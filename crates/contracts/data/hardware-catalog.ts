// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Trusted authoring data; the engine consumes only the generated inert JSON.
// The two software references are declared specifications (machine: null);
// every other setup is derived from machine-descriptions.ts.
import type {
  AabbMm,
  HardwareCatalog,
  HardwareModelDefinition,
  PlateDefinition,
} from "../../../packages/protocol/src/generated.ts";
import cartesian from "../../../fixtures/manufacturing/software-cartesian.printer.ts";
import marlin from "../../../fixtures/manufacturing/software-marlin.printer.ts";
const model = {
  id: "spiling.software-cartesian",
  vendor: "Spiling",
  model: "Cartesian software reference",
  source: "Spiling software declarations; no physical qualification",
  mounting_interface: "spiling.reference.300",
  declared_volume_mm: cartesian.build_envelope,
} satisfies HardwareModelDefinition;
const box = (x: number, y: number, z: number): AabbMm => ({
  min: [0, 0, 0],
  max: [x, y, z],
});
// Models for machine-description setups (machine-descriptions.ts); the engine
// derives each setup and its stock sheet from the machine facts. Vendor/model
// text matches printer-references.ts so a reference finds its setup.
const described = [
  {
    id: "prusa.mk4s",
    vendor: "Prusa Research",
    model: "Original Prusa MK4S",
    source: "https://www.prusa3d.com/product/original-prusa-mk4s-3d-printer-5/",
    mounting_interface: "prusa.mk4s.sheet",
    declared_volume_mm: box(250, 210, 220),
  },
  {
    id: "prusa.core-one",
    vendor: "Prusa Research",
    model: "Prusa CORE One",
    source: "https://www.prusa3d.com/product/prusa-core-one/",
    mounting_interface: "prusa.core-one.sheet",
    declared_volume_mm: box(250, 220, 270),
  },
  {
    id: "bambulab.a1",
    vendor: "Bambu Lab",
    model: "A1",
    source: "https://bambulab.com/en/a1/tech-specs",
    mounting_interface: "bambulab.a1.plate",
    declared_volume_mm: box(256, 256, 256),
  },
  {
    id: "bambulab.a1-mini",
    vendor: "Bambu Lab",
    model: "A1 mini",
    source: "https://bambulab.com/en/a1-mini/tech-specs",
    mounting_interface: "bambulab.a1-mini.plate",
    declared_volume_mm: box(180, 180, 180),
  },
  {
    id: "bambulab.p1s",
    vendor: "Bambu Lab",
    model: "P1S",
    source: "https://us.store.bambulab.com/products/p1s",
    mounting_interface: "bambulab.p1s.plate",
    // Bambu Studio printable_height 250 (published volume 256 high).
    declared_volume_mm: box(256, 256, 250),
  },
  {
    id: "bambulab.p1p",
    vendor: "Bambu Lab",
    model: "P1P",
    source: "https://public-cdn.bambulab.com/store/bambulab-P1P-tech-specs.pdf",
    mounting_interface: "bambulab.p1p.plate",
    // Bambu Studio printable_height 250 (published volume 256 high).
    declared_volume_mm: box(256, 256, 250),
  },
  {
    id: "bambulab.x1c",
    vendor: "Bambu Lab",
    model: "X1 Carbon",
    source: "https://public-cdn.bambulab.com/store/bambulab-X1-carbon-tech-specs.pdf",
    mounting_interface: "bambulab.x1c.plate",
    // Bambu Studio printable_height 250 (published volume 256 high).
    declared_volume_mm: box(256, 256, 250),
  },
  {
    id: "bambulab.x1e",
    vendor: "Bambu Lab",
    model: "X1E",
    source: "https://cdn1.bambulab.com/x1e/spec/X1E%20Spec(EN).pdf",
    mounting_interface: "bambulab.x1e.plate",
    // Bambu Studio printable_height 250 (published volume 256 high).
    declared_volume_mm: box(256, 256, 250),
  },
  {
    id: "creality.ender-3-v3-se",
    vendor: "Creality",
    model: "Ender-3 V3 SE",
    source: "https://www.creality.com/products/creality-ender-3-v3-se",
    mounting_interface: "creality.ender-3-v3-se.plate",
    declared_volume_mm: box(220, 220, 250),
  },
  {
    id: "voron.24-300",
    vendor: "Voron Design",
    model: "Voron 2.4 300",
    source: "https://vorondesign.com/voron2.4",
    mounting_interface: "voron.24-300.plate",
    declared_volume_mm: box(300, 300, 280),
  },
  {
    id: "voron.24-350",
    vendor: "Voron Design",
    model: "Voron 2.4 350",
    source: "https://vorondesign.com/voron2.4",
    mounting_interface: "voron.24-350.plate",
    declared_volume_mm: box(350, 350, 330),
  },
  {
    id: "voron.trident-300",
    vendor: "Voron Design",
    model: "Voron Trident 300",
    source: "https://vorondesign.com/voron_trident",
    mounting_interface: "voron.trident-300.plate",
    declared_volume_mm: box(300, 300, 250),
  },
  {
    id: "generic.klipper-cartesian",
    vendor: "Generic",
    model: "Klipper Cartesian",
    source: "Spiling generic family defaults sized for modern printers; edit to match the machine",
    mounting_interface: "generic.klipper-cartesian.plate",
    declared_volume_mm: box(350, 350, 350),
  },
  {
    id: "generic.marlin-bedslinger",
    vendor: "Generic",
    model: "Marlin bed-slinger",
    source: "Spiling generic family defaults sized for modern printers; edit to match the machine",
    mounting_interface: "generic.marlin-bedslinger.plate",
    declared_volume_mm: box(300, 300, 300),
  },
] satisfies HardwareModelDefinition[];
const plate = {
  id: "spiling.reference.300.plate",
  label: "300 mm reference sheet",
  mounting_interface: model.mounting_interface,
  thickness_mm: 1,
  surface_z_mm: 0,
  source: "Spiling software declaration",
  faces: [
    {
      key: "textured",
      label: "Textured face",
      surface: "declared textured",
      usable_mm: cartesian.build_envelope,
      keepouts_mm: [],
      max_bed_celsius: 110,
    },
    {
      key: "smooth",
      label: "Smooth face",
      surface: "declared smooth",
      usable_mm: cartesian.build_envelope,
      keepouts_mm: [],
      max_bed_celsius: 100,
    },
  ],
} satisfies PlateDefinition;
export default {
  models: [
    model,
    ...described,
    {
      id: "bambulab.h2c",
      vendor: "Bambu Lab",
      model: "H2C",
      source: "Catalog identity only; no Spiling backend or qualified machine setup",
      mounting_interface: "bambulab.h2-series",
      declared_volume_mm: null,
    },
  ],
  setups: [
    {
      id: "spiling.reference.cartesian.04",
      label: "Diagnostic Cartesian · 0.4 mm",
      model,
      machine: null,
      printer: cartesian,
    },
    {
      id: "spiling.reference.marlin.04",
      label: "Marlin software reference · 0.4 mm",
      model,
      machine: null,
      printer: marlin,
    },
  ],
  plates: [plate],
} satisfies HardwareCatalog;
