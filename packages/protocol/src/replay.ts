/*!
 * SPDX-FileCopyrightText: 2026 Spiling contributors
 * SPDX-License-Identifier: OSL-3.0
 * Licensed under the Open Software License version 3.0
 */
import {
  MAX_REPLAY_DISPLAY_BYTES,
  MAX_REPLAY_EVENTS,
  REPLAY_HEADER_BYTES,
  REPLAY_RECORD_BYTES,
  REPLAY_PAGE_EVENTS,
  MAX_PLAN_COUNT,
  MAX_MANUFACTURING_PROGRAM_BYTES,
  MAX_MANUFACTURING_LABEL_BYTES,
  MAX_PROCESS_REGIONS,
} from "./generated.ts";
import type { ReplayDisplayDescriptor } from "./generated.ts";
import { bounds, hash, keys, uint, verifyHash, zero } from "./display.ts";

export type ReplayKind = 0 | 1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 | 9 | 10 | 11 | 12 | 13 | 14 | 15;
export const REPLAY_KIND_LABELS = [
  "travel",
  "perimeter",
  "solid_fill",
  "bottom_skin",
  "top_skin",
  "sparse_fill",
  "lifecycle_travel",
  "prime",
  "bridge",
  "support",
  "support_interface",
  "retract",
  "unretract",
  "separator_wall",
  "tool_epoch",
  "waste",
] as const;
export const REPLAY_LIFECYCLE_LAYER = 0xffffffff;

export interface DecodedReplayDisplay {
  readonly bytes: ArrayBuffer;
  readonly eventCount: number;
  readonly depositionCount: number;
  readonly travelCount: number;
  readonly layerCount: number;
  readonly lifecycleCount: number;
  readonly processCount: number;
  readonly toolEpochCount: number;
  readonly wasteCount: number;
  activeTool(index: number): number;
  readonly boundsMm: { min: [number, number, number]; max: [number, number, number] };
  position(index: number): [number, number, number];
  extrusion(index: number): number;
  feed(index: number): number;
  sourceLine(index: number): number;
  layer(index: number): number;
  kind(index: number): ReplayKind;
  knownStart(index: number): boolean;
  /** Nominal expected-plan association; never a physical bead measurement. */
  association(index: number): {
    beadWidthMm: number;
    physicalZMm: [number, number];
    regionalOwner: number | "mandatory_skin" | "wall" | null;
  } | null;
}
export class ReplayDecodeError extends Error {
  constructor(message: string) {
    super(`Invalid SPLR replay: ${message}`);
    this.name = "ReplayDecodeError";
  }
}
const fail = (message: string): never => {
  throw new ReplayDecodeError(message);
};
const E_TICKS_PER_MM = 100_000_000;
const MAX_UPPER_Z_DELTA_NM = 500;
const posMm = (um: number): number => um / 1_000;
const physZMm = (zUm: number, deltaNm: number): number => (zUm * 1_000 + deltaNm) / 1_000_000;

/** Borrow immutable bytes; independent actual-program verification remains native-owned. */
export async function decodeReplayDisplay(
  bytes: ArrayBuffer,
  descriptor: ReplayDisplayDescriptor,
): Promise<DecodedReplayDisplay> {
  keys(descriptor, ["info", "resource", "pages"], fail);
  const { info, resource } = descriptor;
  keys(
    info,
    [
      "schema_version",
      "bundle_hash",
      "verifier_version",
      "frame",
      "event_count",
      "deposition_count",
      "travel_count",
      "layer_count",
      "lifecycle_count",
      "process_count",
      "tool_epoch_count",
      "waste_count",
      "bounds_mm",
    ],
    fail,
  );
  keys(resource, ["name", "size_bytes", "sha256", "media_type"], fail);
  hash(info.bundle_hash, fail);
  hash(resource.sha256, fail);
  if (info.schema_version !== 8 || info.frame !== "right_handed_millimetres")
    fail("unsupported schema or coordinate frame");
  if (
    typeof info.verifier_version !== "string" ||
    info.verifier_version.length === 0 ||
    new TextEncoder().encode(info.verifier_version).byteLength > MAX_MANUFACTURING_LABEL_BYTES ||
    /[\u0000-\u001f\u007f]/.test(info.verifier_version)
  )
    fail("invalid verifier version");
  uint(info.event_count, "event count", fail, 2, MAX_REPLAY_EVENTS);
  uint(info.deposition_count, "deposition count", fail, 1, MAX_PLAN_COUNT);
  uint(info.travel_count, "travel count", fail, 1, MAX_PLAN_COUNT);
  uint(info.layer_count, "layer count", fail, 1, MAX_PLAN_COUNT);
  uint(info.lifecycle_count, "lifecycle count", fail, 0, 4);
  uint(info.process_count, "process count", fail, 0, MAX_PLAN_COUNT);
  uint(info.tool_epoch_count, "tool epoch count", fail, 0, MAX_PLAN_COUNT);
  uint(info.waste_count, "waste count", fail, 0, info.deposition_count);
  const dual = info.tool_epoch_count > 0;
  if (
    dual
      ? info.tool_epoch_count < info.layer_count + 1 ||
        info.tool_epoch_count > 2 * info.layer_count + 1 ||
        info.waste_count !== 2 * info.layer_count ||
        info.lifecycle_count !== 2 ||
        info.process_count !== 2 * info.tool_epoch_count - 2
      : info.waste_count !== 0
  )
    fail("inconsistent routed counts");
  if (
    info.lifecycle_count !== 0 &&
    info.lifecycle_count !== 4 &&
    !(info.lifecycle_count === 2 && info.tool_epoch_count > 0)
  )
    fail("unsupported lifecycle count");
  if (
    info.event_count !==
    info.deposition_count +
      info.travel_count +
      info.lifecycle_count +
      info.process_count +
      info.tool_epoch_count
  )
    fail("count mismatch");
  bounds(info.bounds_mm, fail);
  const length = REPLAY_HEADER_BYTES + REPLAY_RECORD_BYTES * info.event_count;
  if (
    !(bytes instanceof ArrayBuffer) ||
    bytes.byteLength !== length ||
    length > MAX_REPLAY_DISPLAY_BYTES
  )
    fail("payload size does not exactly match bounded counts");
  if (
    resource.size_bytes !== String(length) ||
    resource.media_type !== "application/x-spiling-replay-motion" ||
    resource.name !== `artifacts/${resource.sha256}`
  )
    fail("resource descriptor mismatch");
  const data = new DataView(bytes, 0, length);
  if (
    data.getUint32(0, true) !== 0x524c5053 ||
    data.getUint16(4, true) !== 8 ||
    data.getUint16(6, true) !== REPLAY_HEADER_BYTES ||
    data.getUint32(12, true) !== REPLAY_RECORD_BYTES
  )
    fail("magic, schema or stride mismatch");
  for (const [offset, value] of [
    [8, info.event_count],
    [16, info.deposition_count],
    [20, info.travel_count],
    [24, info.layer_count],
    [28, info.lifecycle_count],
    [88, info.process_count],
    [92, info.tool_epoch_count],
  ])
    if (data.getUint32(offset!, true) !== value) fail("header/descriptor count mismatch");
  zero(data, 80, 88, fail);
  const minUm: [number, number, number] = [Infinity, Infinity, Infinity];
  const maxUm: [number, number, number] = [-Infinity, -Infinity, -Infinity];
  for (let axis = 0; axis < 3; axis++) {
    if (
      data.getFloat64(32 + axis * 8, true) !== info.bounds_mm.min[axis] ||
      data.getFloat64(56 + axis * 8, true) !== info.bounds_mm.max[axis]
    )
      fail("header bounds mismatch");
  }
  let deposition = 0,
    travel = 0,
    lifecycle = 0,
    lifecyclePhase = 0,
    lastLayer = 0,
    layerDepositions = 0,
    lastLine = 0,
    lastDeposits = false,
    lastE = 0n;
  let process = 0;
  let retractedE: bigint | undefined;
  let epochs = 0,
    waste = 0,
    activeTool = 0;
  const debts: (bigint | undefined)[] = [undefined, undefined];
  let layerWaste = [false, false],
    layerModel = false;
  let epochWaste = 0,
    epochModel = 0;
  for (let index = 0; index < info.event_count; index++) {
    const start = REPLAY_HEADER_BYTES + index * REPLAY_RECORD_BYTES;
    let moved = false;
    for (let axis = 0; axis < 3; axis++) {
      const coordinate = data.getInt32(start + axis * 4, true);
      minUm[axis] = Math.min(minUm[axis]!, coordinate);
      maxUm[axis] = Math.max(maxUm[axis]!, coordinate);
      if (index > 0 && coordinate !== data.getInt32(start - REPLAY_RECORD_BYTES + axis * 4, true))
        moved = true;
    }
    const e = data.getBigInt64(start + 12, true);
    const feedDmm = data.getUint32(start + 20, true);
    const line = data.getUint32(start + 24, true);
    const tool = data.getUint16(start + 28, true);
    const kind = data.getUint8(start + 30);
    const flags = data.getUint8(start + 31);
    const widthNm = data.getUint32(start + 32, true);
    const loDeltaNm = data.getInt32(start + 36, true);
    const hiDeltaNm = data.getInt32(start + 40, true);
    const owner = data.getUint32(start + 44, true);
    const layer = data.getUint32(start + 48, true);
    if (
      (e < 0n && kind !== 11 && retractedE === undefined) ||
      (kind === 14 ? feedDmm !== 0 : feedDmm === 0)
    )
      fail("invalid extrusion or feed");
    uint(line, "source line", fail, 1, MAX_MANUFACTURING_PROGRAM_BYTES);
    // One arc command replays as its planned edges: consecutive depositions
    // may share its line. Lines never go back.
    const deposits =
      (kind >= 1 && kind <= 5) || (kind >= 8 && kind <= 10) || kind === 13 || kind === 15;
    if (line < lastLine || (line === lastLine && !(lastDeposits && deposits)))
      fail("source line sequence is not increasing");
    const associated =
      (kind >= 1 && kind <= 5) || (kind >= 8 && kind <= 10) || kind === 13 || kind === 15;
    if (kind > 15 || flags !== ((kind === 14 || index === 0 ? 0 : 1) | (associated ? 2 : 0)))
      fail("unknown kind or invalid association/start flags");
    if (tool > 1 || (kind !== 14 && tool !== activeTool)) fail("active tool changes outside epoch");
    if (dual && lifecyclePhase !== 0 && kind !== 6) fail("body after final lifecycle");
    if (dual && (kind === 9 || kind === 10 || kind === 13))
      fail("unsupported routed deposition role");
    if (dual && kind !== 6 && layer !== lastLayer) {
      if (
        layer !== lastLayer + 1 ||
        !layerWaste.every(Boolean) ||
        !layerModel ||
        ![0, 11, 14].includes(kind)
      )
        fail("incomplete fixed-dual service layer");
      lastLayer = layer;
      layerWaste = [false, false];
      layerModel = false;
      layerDepositions = 0;
    }
    if (kind === 14) {
      if (
        !dual ||
        e !== 0n ||
        (epochs === 0 && (tool !== 0 || layer !== 0)) ||
        (epochs > 0 && tool === activeTool) ||
        layerWaste[tool] ||
        (epochs > 0 && (epochWaste !== 1 || retractedE === undefined))
      )
        fail("invalid tool epoch");
      if (epochs > 0) debts[activeTool] = retractedE === undefined ? undefined : retractedE - lastE;
      activeTool = tool;
      retractedE = debts[tool];
      lastE = 0n;
      epochs++;
      epochWaste = 0;
      epochModel = 0;
    }
    if (associated) {
      if (
        widthNm === 0 ||
        loDeltaNm >= hiDeltaNm ||
        Math.abs(hiDeltaNm) > MAX_UPPER_Z_DELTA_NM ||
        (owner < 0xfffffffd && owner >= MAX_PROCESS_REGIONS)
      )
        fail("invalid nominal deposition association");
      if (kind === 15 && owner !== 0xffffffff) fail("waste has model owner");
    } else {
      if (widthNm !== 0 || loDeltaNm !== 0 || hiDeltaNm !== 0)
        fail("nondeposition association dimensions");
      if (owner !== 0xffffffff) fail("nondeposition association owner");
    }
    if (index === 0 && (dual ? kind !== 14 : kind !== 0 && kind !== 6))
      fail("invalid initial endpoint");
    if (kind === 6 || kind === 7) {
      if (
        (info.lifecycle_count !== 4 && info.lifecycle_count !== 2) ||
        layer !== REPLAY_LIFECYCLE_LAYER
      )
        fail("invalid lifecycle layer attribution");
      if (
        kind !== (info.lifecycle_count === 2 ? 6 : lifecyclePhase === 1 ? 7 : 6) ||
        lifecyclePhase >= info.lifecycle_count ||
        (info.lifecycle_count === 4 && retractedE !== undefined) ||
        (info.lifecycle_count === 4 && lifecyclePhase < 2 && deposition !== 0) ||
        ((info.lifecycle_count === 2 || lifecyclePhase >= 2) &&
          (deposition !== info.deposition_count || travel !== info.travel_count))
      )
        fail("invalid lifecycle sequence");
      if (
        lifecyclePhase === (info.lifecycle_count === 2 ? 0 : 2) &&
        (data.getInt32(start, true) !== data.getInt32(start - REPLAY_RECORD_BYTES, true) ||
          data.getInt32(start + 4, true) !== data.getInt32(start - REPLAY_RECORD_BYTES + 4, true) ||
          data.getInt32(start + 8, true) <= data.getInt32(start - REPLAY_RECORD_BYTES + 8, true))
      )
        fail("final lift must be vertical with increasing Z");
      if (
        lifecyclePhase === (info.lifecycle_count === 2 ? 1 : 3) &&
        data.getInt32(start + 8, true) !== data.getInt32(start - REPLAY_RECORD_BYTES + 8, true)
      )
        fail("park must retain clearance Z");
      if (kind === 7) {
        if (index === 0 || !moved || e <= lastE)
          fail("prime needs known nonzero movement and increasing extrusion");
      } else if (e !== lastE) fail("lifecycle travel changes extrusion");
      lifecycle++;
      lifecyclePhase++;
    } else {
      if (info.lifecycle_count === 4 && lifecyclePhase !== 2)
        fail("body outside lifecycle boundaries");
      const startupRetraction =
        kind === 11 &&
        process === 0 &&
        info.lifecycle_count === 4 &&
        lifecyclePhase === 2 &&
        index > 0;
      if (
        layer >= info.layer_count ||
        (kind !== 14 &&
          deposition === 0 &&
          travel === 0 &&
          ((!startupRetraction && kind !== 0) || layer !== 0))
      )
        fail("body must start with layer-zero travel or complete-job retraction");
      if (layer !== lastLayer) {
        if (
          layer <= lastLayer ||
          (travel !== 0 && layerDepositions === 0) ||
          (kind !== 0 && kind !== 11 && kind !== 14)
        )
          fail("invalid layer sequence");
        layerDepositions = 0;
        lastLayer = layer;
      }
      if (kind === 14) {
        // An epoch establishes the new tip frame, never a motion or deposition.
      } else if (kind === 0) {
        travel++;
        if (e !== lastE) fail("travel changes extrusion");
      } else if (kind === 11 || kind === 12) {
        if (index === 0 || moved) fail("process extrusion must be known and stationary");
        if (kind === 11) {
          if (retractedE !== undefined || e >= lastE || (dual && epochWaste !== 1))
            fail("invalid retraction");
          retractedE = lastE;
        } else {
          if (
            e <= lastE ||
            retractedE === undefined ||
            (dual
              ? retractedE !== e || epochWaste !== 0 || epochModel !== 0
              : retractedE !== e)
          )
            fail("invalid recovery");
          retractedE = undefined;
        }
        process++;
      } else {
        if (dual && kind !== 15 && !layerWaste[activeTool]) fail("model before layer waste");
        if (index === 0 || !moved || e <= lastE || retractedE !== undefined)
          fail("deposition needs known nonzero movement and recovered increasing extrusion");
        deposition++;
        if (kind === 15) {
          if (!dual || layerWaste[activeTool]) fail("invalid epoch waste");
          layerWaste[activeTool] = true;
          epochWaste = 1;
          epochModel = 0;
          waste++;
        } else if (dual) {
          if (epochWaste !== 1) fail("model before epoch waste");
          epochModel++;
          layerModel = true;
        }
        layerDepositions++;
      }
    }
    lastE = e;
    lastLine = line;
    lastDeposits = deposits;
  }
  const min: [number, number, number] = [posMm(minUm[0]), posMm(minUm[1]), posMm(minUm[2])];
  const max: [number, number, number] = [posMm(maxUm[0]), posMm(maxUm[1]), posMm(maxUm[2])];
  if (
    deposition !== info.deposition_count ||
    travel !== info.travel_count ||
    lifecycle !== info.lifecycle_count ||
    process !== info.process_count ||
    epochs !== info.tool_epoch_count ||
    waste !== info.waste_count ||
    (dual && epochWaste !== 1) ||
    (dual &&
      (debts[1 - activeTool] === undefined ||
        retractedE === undefined ||
        !layerWaste.every(Boolean) ||
        !layerModel)) ||
    (info.tool_epoch_count === 0 && retractedE !== undefined) ||
    lastLayer + 1 !== info.layer_count ||
    layerDepositions === 0
  )
    fail("actual counts or layers mismatch");
  for (let axis = 0; axis < 3; axis++)
    if (min[axis] !== info.bounds_mm.min[axis] || max[axis] !== info.bounds_mm.max[axis])
      fail("bounds do not exactly cover actual endpoints");
  if (
    !Array.isArray(descriptor.pages) ||
    descriptor.pages.length !== Math.ceil(info.event_count / REPLAY_PAGE_EVENTS)
  )
    fail("page index count mismatch");
  for (let pageIndex = 0; pageIndex < descriptor.pages.length; pageIndex++) {
    const page = descriptor.pages[pageIndex]!;
    keys(
      page,
      [
        "first_event",
        "event_count",
        "hash",
        "first_line",
        "last_line",
        "first_layer",
        "last_layer",
        "bounds_mm",
        "physical_z_mm",
      ],
      fail,
    );
    const first = pageIndex * REPLAY_PAGE_EVENTS,
      count = Math.min(REPLAY_PAGE_EVENTS, info.event_count - first);
    if (page.first_event !== first || page.event_count !== count) fail("page ordinal mismatch");
    hash(page.hash, fail);
    bounds(page.bounds_mm, fail);
    const pageMinUm = [Infinity, Infinity, Infinity],
      pageMaxUm = [-Infinity, -Infinity, -Infinity];
    let lowerNm = Infinity,
      upperNm = -Infinity,
      firstLayer = 0xffffffff,
      lastLayer = 0xffffffff;
    for (let j = 0; j < count; j++) {
      const at = REPLAY_HEADER_BYTES + (first + j) * REPLAY_RECORD_BYTES;
      for (let axis = 0; axis < 3; axis++) {
        const v = data.getInt32(at + axis * 4, true);
        pageMinUm[axis] = Math.min(pageMinUm[axis]!, v);
        pageMaxUm[axis] = Math.max(pageMaxUm[axis]!, v);
      }
      const layer = data.getUint32(at + 48, true);
      if (layer !== 0xffffffff) {
        firstLayer = Math.min(firstLayer, layer);
        lastLayer = lastLayer === 0xffffffff ? layer : Math.max(lastLayer, layer);
      }
      const associated = (data.getUint8(at + 31) & 2) !== 0;
      const zUm = data.getInt32(at + 8, true);
      const zNm = zUm * 1_000;
      lowerNm = Math.min(lowerNm, associated ? zNm + data.getInt32(at + 36, true) : zNm);
      upperNm = Math.max(upperNm, associated ? zNm + data.getInt32(at + 40, true) : zNm);
    }
    const pageMin = pageMinUm.map(posMm);
    const pageMax = pageMaxUm.map(posMm);
    const lower = lowerNm / 1_000_000;
    const upper = upperNm / 1_000_000;
    if (
      page.first_line !==
        data.getUint32(REPLAY_HEADER_BYTES + first * REPLAY_RECORD_BYTES + 24, true) ||
      page.last_line !==
        data.getUint32(
          REPLAY_HEADER_BYTES + (first + count - 1) * REPLAY_RECORD_BYTES + 24,
          true,
        ) ||
      page.first_layer !== firstLayer ||
      page.last_layer !== lastLayer ||
      !Array.isArray(page.physical_z_mm) ||
      page.physical_z_mm.length !== 2 ||
      page.physical_z_mm[0] !== lower ||
      page.physical_z_mm[1] !== upper ||
      pageMin.some((v, a) => v !== page.bounds_mm.min[a]) ||
      pageMax.some((v, a) => v !== page.bounds_mm.max[a])
    )
      fail("page metadata mismatch");
    await verifyHash(
      bytes,
      REPLAY_HEADER_BYTES + first * REPLAY_RECORD_BYTES,
      count * REPLAY_RECORD_BYTES,
      page.hash,
      fail,
    );
  }
  await verifyHash(bytes, 0, length, resource.sha256, fail);
  const offset = (index: number): number => {
    uint(index, "event index", fail, 0, info.event_count - 1);
    return REPLAY_HEADER_BYTES + index * REPLAY_RECORD_BYTES;
  };
  return Object.freeze({
    bytes,
    eventCount: info.event_count,
    depositionCount: deposition,
    travelCount: travel,
    lifecycleCount: lifecycle,
    processCount: process,
    toolEpochCount: epochs,
    wasteCount: waste,
    activeTool: (index: number) => data.getUint16(offset(index) + 28, true),
    layerCount: info.layer_count,
    boundsMm: { min, max },
    position(index: number): [number, number, number] {
      const start = offset(index);
      return [
        posMm(data.getInt32(start, true)),
        posMm(data.getInt32(start + 4, true)),
        posMm(data.getInt32(start + 8, true)),
      ];
    },
    extrusion: (index: number) => Number(data.getBigInt64(offset(index) + 12, true)) / E_TICKS_PER_MM,
    feed: (index: number) => data.getUint32(offset(index) + 20, true) / 10,
    sourceLine: (index: number) => data.getUint32(offset(index) + 24, true),
    layer: (index: number) => data.getUint32(offset(index) + 48, true),
    kind: (index: number) => data.getUint8(offset(index) + 30) as ReplayKind,
    knownStart: (index: number) => (data.getUint8(offset(index) + 31) & 1) !== 0,
    association(index: number) {
      const start = offset(index);
      if ((data.getUint8(start + 31) & 2) === 0) return null;
      const owner = data.getUint32(start + 44, true);
      const zUm = data.getInt32(start + 8, true);
      return {
        beadWidthMm: data.getUint32(start + 32, true) / 1_000_000,
        physicalZMm: [
          physZMm(zUm, data.getInt32(start + 36, true)),
          physZMm(zUm, data.getInt32(start + 40, true)),
        ] as [number, number],
        regionalOwner:
          owner === 0xffffffff
            ? null
            : owner === 0xfffffffe
              ? ("mandatory_skin" as const)
              : owner === 0xfffffffd
                ? ("wall" as const)
                : owner,
      };
    },
  });
}
