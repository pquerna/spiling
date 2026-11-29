/*!
 * SPDX-FileCopyrightText: 2026 Spiling contributors
 * SPDX-License-Identifier: OSL-3.0
 * Licensed under the Open Software License version 3.0
 */
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { decodeReplayDisplay, ReplayDecodeError } from "../src/replay.ts";
import { REPLAY_HEADER_BYTES, REPLAY_RECORD_BYTES, REPLAY_PAGE_EVENTS } from "../src/generated.ts";
import type { ReplayDisplayDescriptor } from "../src/generated.ts";

const REC = REPLAY_RECORD_BYTES;
const atRec = (index: number) => REPLAY_HEADER_BYTES + index * REC;
const OFF_E = 12;
const OFF_FEED = 20;
const OFF_LINE = 24;
const OFF_TOOL = 28;
const OFF_KIND = 30;
const OFF_FLAGS = 31;
const OFF_WIDTH = 32;
const OFF_Z_LO_DELTA = 36;
const OFF_Z_HI_DELTA = 40;
const OFF_OWNER = 44;
const OFF_LAYER = 48;
const e8 = (mm: number): bigint => BigInt(Math.round(mm * 100_000_000));
const um = (mm: number): number => Math.round(mm * 1_000);

// Produced by the native independent inspector, not a TypeScript invented verified model.
const fixture: {
  encoding: string;
  descriptor: ReplayDisplayDescriptor;
  data: string;
  actual_positions: number[][];
  program: string;
} = JSON.parse(
  readFileSync(new URL("../../../fixtures/protocol/replay.json", import.meta.url), "utf8"),
);
assert.equal(fixture.encoding, "hex");
const golden = Uint8Array.from(Buffer.from(fixture.data, "hex")).buffer;
const descriptor = fixture.descriptor;
async function rehash(bytes: ArrayBuffer, base = descriptor): Promise<ReplayDisplayDescriptor> {
  const result = structuredClone(base);
  result.resource.sha256 = Buffer.from(await crypto.subtle.digest("SHA-256", bytes)).toString(
    "hex",
  );
  result.resource.name = `artifacts/${result.resource.sha256}`;
  const data = new DataView(bytes);
  result.pages = [];
  for (let first = 0; first < result.info.event_count; first += REPLAY_PAGE_EVENTS) {
    const count = Math.min(REPLAY_PAGE_EVENTS, result.info.event_count - first),
      minUm: [number, number, number] = [Infinity, Infinity, Infinity],
      maxUm: [number, number, number] = [-Infinity, -Infinity, -Infinity];
    let lowerNm = Infinity,
      upperNm = -Infinity,
      firstLayer = 0xffffffff,
      lastLayer = 0xffffffff;
    for (let j = 0; j < count; j++) {
      const at = atRec(first + j);
      for (let axis = 0; axis < 3; axis++) {
        const v = data.getInt32(at + axis * 4, true);
        minUm[axis] = Math.min(minUm[axis]!, v);
        maxUm[axis] = Math.max(maxUm[axis]!, v);
      }
      const layer = data.getUint32(at + OFF_LAYER, true);
      if (layer !== 0xffffffff) {
        firstLayer = Math.min(firstLayer, layer);
        lastLayer = lastLayer === 0xffffffff ? layer : Math.max(lastLayer, layer);
      }
      const associated = (data.getUint8(at + OFF_FLAGS) & 2) !== 0;
      const zNm = data.getInt32(at + 8, true) * 1_000;
      lowerNm = Math.min(lowerNm, associated ? zNm + data.getInt32(at + OFF_Z_LO_DELTA, true) : zNm);
      upperNm = Math.max(upperNm, associated ? zNm + data.getInt32(at + OFF_Z_HI_DELTA, true) : zNm);
    }
    const at = atRec(first);
    result.pages.push({
      first_event: first,
      event_count: count,
      hash: Buffer.from(
        await crypto.subtle.digest("SHA-256", bytes.slice(at, at + count * REC)),
      ).toString("hex"),
      first_line: data.getUint32(at + OFF_LINE, true),
      last_line: data.getUint32(at + (count - 1) * REC + OFF_LINE, true),
      first_layer: firstLayer,
      last_layer: lastLayer,
      bounds_mm: {
        min: [minUm[0] / 1_000, minUm[1] / 1_000, minUm[2] / 1_000],
        max: [maxUm[0] / 1_000, maxUm[1] / 1_000, maxUm[2] / 1_000],
      },
      physical_z_mm: [lowerNm / 1_000_000, upperNm / 1_000_000],
    });
  }
  return result;
}

test("native actual replay exposes borrowed strided SPLR8 integer-tick bytes and unknown first endpoint", async () => {
  const replay = await decodeReplayDisplay(golden, descriptor);
  assert.equal(replay.bytes, golden);
  assert.equal(replay.eventCount, descriptor.info.event_count);
  assert.equal(replay.processCount, descriptor.info.process_count);
  assert.equal(replay.lifecycleCount, descriptor.info.lifecycle_count);
  assert.equal(replay.toolEpochCount, 0);
  assert.equal(replay.wasteCount, 0);
  assert.equal(replay.activeTool(0), 0);
  assert.deepEqual(fixture.actual_positions.slice(0, 4), [
    [1, 1, 0.4],
    [5, 1, 0.4],
    [5, 1, 0.4],
    [9, 1, 0.4],
  ]);
  assert.deepEqual(
    [0, 1, 2, 3].map((event) => replay.position(event)),
    fixture.actual_positions.slice(0, 4),
  );
  assert.equal(replay.position(0)[0], 1); // Actual emitted rounding, not planner's 1.0000004.
  assert.equal(replay.kind(0), 0);
  assert.equal(replay.knownStart(0), false);
  assert.equal(replay.extrusion(0), 0);
  const data = new DataView(golden);
  for (let event = 0; event < replay.eventCount; event++) {
    assert.deepEqual(
      replay.position(event),
      [0, 4, 8].map((axis) => data.getInt32(atRec(event) + axis, true) / 1_000),
    );
    assert.equal(replay.knownStart(event), event > 0);
  }
  assert.throws(() => replay.position(-1), ReplayDecodeError);
  assert.throws(() => replay.feed(replay.eventCount), ReplayDecodeError);
  assert.throws(() => replay.layer(0.5), ReplayDecodeError);
});

test("native replay preserves actual program absolute E and source lines", async () => {
  const replay = await decodeReplayDisplay(golden, descriptor);
  const motion = fixture.program
    .split("\n")
    .map((line, index) => ({ line, sourceLine: index + 1 }))
    .filter(({ line }) => line.startsWith("G0 X") || line.startsWith("G1 X"));
  assert.equal(motion.length, replay.eventCount);
  let extrusion = 0;
  for (let event = 0; event < motion.length; event++) {
    const command = motion[event]!;
    const token = command.line.match(/(?:^| )E(-?\d+(?:\.\d+)?)(?= |$)/);
    if (token) extrusion = Number(token[1]);
    assert.equal(replay.extrusion(event), extrusion);
    assert.equal(replay.sourceLine(event), command.sourceLine);
  }
});

test("native coarse sparse golden distinguishes associated stroke height from fine schedule", async () => {
  const fixture: {
    encoding: string;
    descriptor: ReplayDisplayDescriptor;
    data: string;
    actual_positions: number[][];
    program: string;
  } = JSON.parse(
    readFileSync(new URL("../../../fixtures/protocol/replay-sparse.json", import.meta.url), "utf8"),
  );
  assert.equal(fixture.encoding, "hex");
  const bytes = Uint8Array.from(Buffer.from(fixture.data, "hex")).buffer;
  const replay = await decodeReplayDisplay(bytes, fixture.descriptor);
  assert.equal(replay.layerCount, 3);
  let coarse = 0,
    fine = 0;
  for (let event = 0; event < replay.eventCount; event++) {
    assert.deepEqual(replay.position(event), fixture.actual_positions[event]);
    const association = replay.association(event);
    if (!association) {
      assert.ok([0, 6, 7, 11, 12].includes(replay.kind(event)));
      continue;
    }
    assert.equal(association.beadWidthMm, 0.45);
    const height = association.physicalZMm[1] - association.physicalZMm[0];
    if (replay.kind(event) === 5) {
      assert.deepEqual(association.physicalZMm, [0.1, 0.3]);
      assert.equal(replay.layer(event), 2);
      assert.ok(height > 0.1, "coarse association spans fine schedule layers");
      coarse++;
    } else {
      assert.ok(Math.abs(height - 0.1) < 1e-12, "walls/skins retain fine associated height");
      fine++;
    }
  }
  assert.ok(coarse > 0 && fine > 0);
});

test("native known coincident travel remains a valid event without invented movement", async () => {
  const replay = await decodeReplayDisplay(golden, descriptor);
  let coincident = false;
  for (let event = 1; event < replay.eventCount; event++) {
    if (
      replay.kind(event) === 0 &&
      replay.position(event).every((value, axis) => value === replay.position(event - 1)[axis])
    ) {
      assert.equal(replay.knownStart(event), true);
      assert.equal(replay.extrusion(event), replay.extrusion(event - 1));
      coincident = true;
    }
  }
  assert.ok(coincident, "native fixture must include known coincident travel");
});

const corruptions: [string, (data: DataView) => void][] = [
  ["magic", (data) => data.setUint8(0, 0)],
  ["version", (data) => data.setUint16(4, 1, true)],
  ["obsolete version seven", (data) => data.setUint16(4, 7, true)],
  ["unannounced tool jump", (data) => data.setUint16(atRec(1) + OFF_TOOL, 1, true)],
  ["invalid active tool", (data) => data.setUint16(atRec(0) + OFF_TOOL, 2, true)],
  ["header stride", (data) => data.setUint16(6, 80, true)],
  ["record stride", (data) => data.setUint32(12, 80, true)],
  ["header count", (data) => data.setUint32(8, 0xffffffff, true)],
  ["lifecycle header count", (data) => data.setUint32(28, 1, true)],
  ["reserved tail", (data) => data.setUint8(95, 1)],
  ["unknown kind", (data) => data.setUint8(atRec(0) + OFF_KIND, 0xff)],
  ["unknown flags", (data) => data.setUint8(atRec(0) + OFF_FLAGS, 2)],
  ["invented first start", (data) => data.setUint8(atRec(0) + OFF_FLAGS, 1)],
  ["unknown later start", (data) => data.setUint8(atRec(1) + OFF_FLAGS, 0)],
  ["negative E", (data) => data.setBigInt64(atRec(0) + OFF_E, e8(-1), true)],
  ["zero feed", (data) => data.setUint32(atRec(0) + OFF_FEED, 0, true)],
  ["zero source line", (data) => data.setUint32(atRec(0) + OFF_LINE, 0, true)],
  [
    "reordered source line",
    (data) => data.setUint32(atRec(1) + OFF_LINE, data.getUint32(atRec(0) + OFF_LINE, true), true),
  ],
  [
    "out of range layer",
    (data) => data.setUint32(atRec(0) + OFF_LAYER, descriptor.info.layer_count, true),
  ],
  ["nonzero initial layer", (data) => data.setUint32(atRec(0) + OFF_LAYER, 1, true)],
  ["travel E change", (data) => data.setBigInt64(atRec(0) + OFF_E, e8(1), true)],
  ["header bound", (data) => data.setFloat64(32, data.getFloat64(32, true) - 1, true)],
];
test("nominal associations are strict and separate from byte-derived coordinates", async () => {
  const replay = await decodeReplayDisplay(golden, descriptor);
  assert.equal(replay.association(0), null);
  const deposition = Array.from({ length: replay.eventCount }, (_, event) => event).find(
    (event) => replay.association(event) !== null,
  )!;
  const association = replay.association(deposition)!;
  assert.ok(association.beadWidthMm > 0);
  assert.ok(
    Math.abs(association.physicalZMm[1] - replay.position(deposition)[2]) <= 0.000000500001,
  );
  assert.ok(association.physicalZMm[0] < association.physicalZMm[1]);
  for (const [event, offset, value] of [
    [0, OFF_OWNER, 0],
    [0, OFF_WIDTH, 1_000_000],
    [deposition, OFF_WIDTH, 0],
    [deposition, OFF_Z_LO_DELTA, 0],
    [deposition, OFF_Z_HI_DELTA, 501],
  ]) {
    const bytes = golden.slice(0),
      data = new DataView(bytes);
    const start = atRec(event!) + offset!;
    if (offset === OFF_Z_LO_DELTA || offset === OFF_Z_HI_DELTA) data.setInt32(start, value!, true);
    else data.setUint32(start, value!, true);
    await assert.rejects(decodeReplayDisplay(bytes, await rehash(bytes)), ReplayDecodeError);
  }
});
for (const [name, mutate] of corruptions) {
  test(`replay rejects ${name} even with matching resource hash`, async () => {
    const bytes = golden.slice(0);
    mutate(new DataView(bytes));
    await assert.rejects(decodeReplayDisplay(bytes, await rehash(bytes)), ReplayDecodeError);
  });
}

test("replay rejects zero-distance deposition and unchanged deposition E", async () => {
  const replay = await decodeReplayDisplay(golden, descriptor);
  let deposition = 1;
  while (replay.kind(deposition) === 0) deposition++;
  for (const mutation of ["position", "extrusion"]) {
    const bytes = golden.slice(0),
      data = new DataView(bytes),
      start = atRec(deposition);
    if (mutation === "position") {
      for (let axis = 0; axis < 3; axis++)
        data.setInt32(start + axis * 4, data.getInt32(start - REC + axis * 4, true), true);
    } else data.setBigInt64(start + OFF_E, data.getBigInt64(start - REC + OFF_E, true), true);
    await assert.rejects(decodeReplayDisplay(bytes, await rehash(bytes)), ReplayDecodeError);
  }
});

test("replay rejects descriptor tampering, hash mismatch and trailing/truncated bodies", async () => {
  for (const mutate of [
    (value: ReplayDisplayDescriptor) => {
      value.info.event_count = 419430;
    },
    (value: ReplayDisplayDescriptor) => {
      value.info.travel_count = 300001;
    },
    (value: ReplayDisplayDescriptor) => {
      value.info.layer_count = 4097;
    },
    (value: ReplayDisplayDescriptor) => {
      value.info.lifecycle_count = 2;
    },
    (value: ReplayDisplayDescriptor) => {
      value.info.process_count = 100001;
    },
    (value: ReplayDisplayDescriptor) => {
      value.info.bundle_hash = "not-a-hash";
    },
    (value: ReplayDisplayDescriptor) => {
      value.resource.media_type = "application/octet-stream";
    },
    (value: ReplayDisplayDescriptor) => {
      value.resource.size_bytes = `0${golden.byteLength}`;
    },
    (value: ReplayDisplayDescriptor) => {
      value.resource.sha256 = "0".repeat(64);
      value.resource.name = `artifacts/${value.resource.sha256}`;
    },
    (value: ReplayDisplayDescriptor) => {
      value.info.bounds_mm.max[0] += 1;
    },
  ]) {
    const value = structuredClone(descriptor);
    mutate(value);
    await assert.rejects(decodeReplayDisplay(golden, value), ReplayDecodeError);
  }
  await assert.rejects(decodeReplayDisplay(golden.slice(0, -1), descriptor), ReplayDecodeError);
  await assert.rejects(
    decodeReplayDisplay(new ArrayBuffer(golden.byteLength + 1), descriptor),
    ReplayDecodeError,
  );
});

test("replay rejects loose bounds and attribution without printed layer endpoints", async () => {
  const loose = golden.slice(0),
    data = new DataView(loose);
  data.setFloat64(32, data.getFloat64(32, true) - 1, true);
  const looseDescriptor = await rehash(loose);
  looseDescriptor.info.bounds_mm.min[0] -= 1;
  await assert.rejects(decodeReplayDisplay(loose, looseDescriptor), ReplayDecodeError);

  const bytes = golden.slice(0),
    layers = new DataView(bytes);
  const replay = await decodeReplayDisplay(golden, descriptor);
  for (let event = 1; event < replay.eventCount; event++)
    layers.setUint32(atRec(event) + OFF_LAYER, 1, true);
  layers.setUint32(24, 2, true);
  const emptyLayer = await rehash(bytes);
  emptyLayer.info.layer_count = 2;
  await assert.rejects(decodeReplayDisplay(bytes, emptyLayer), ReplayDecodeError);
});
test("packed schedule may skip internal contact gaps without inventing events", async () => {
  // Structural admission only; native plan replay proves actual contact-gap semantics.
  const bytes = golden.slice(0),
    data = new DataView(bytes);
  data.setUint32(24, 3, true);
  data.setUint32(atRec(2) + OFF_LAYER, 2, true);
  data.setUint32(atRec(3) + OFF_LAYER, 2, true);
  const value = structuredClone(descriptor);
  value.info.layer_count = 3;
  const replay = await decodeReplayDisplay(bytes, await rehash(bytes, value));
  assert.equal(replay.layerCount, 3);
  assert.deepEqual(
    [0, 1, 2, 3].map((event) => replay.layer(event)),
    [0, 0, 2, 2],
  );
  const trailing = structuredClone(value);
  trailing.info.layer_count = 4;
  data.setUint32(24, 4, true);
  await assert.rejects(
    decodeReplayDisplay(bytes, await rehash(bytes, trailing)),
    ReplayDecodeError,
  );
});

test("stationary extrusion and new deposition roles are independently admitted", async () => {
  const native = await decodeReplayDisplay(golden, descriptor);
  const bytes = new ArrayBuffer(golden.byteLength + 2 * REC);
  const raw = new Uint8Array(bytes),
    data = new DataView(bytes);
  raw.set(new Uint8Array(golden, 0, atRec(1)));
  raw.set(new Uint8Array(golden, atRec(1)), atRec(3));
  const value = structuredClone(descriptor);
  value.info.event_count += 2;
  value.info.process_count += 2;
  value.resource.size_bytes = String(bytes.byteLength);
  data.setUint32(8, value.info.event_count, true);
  data.setUint32(88, value.info.process_count, true);
  for (let event = 1; event <= 2; event++) {
    const start = atRec(event);
    raw.set(new Uint8Array(golden, atRec(0), REC), start);
    data.setBigInt64(
      start + OFF_E,
      event === 1 ? e8(native.extrusion(0) - 0.8) : e8(native.extrusion(0)),
      true,
    );
    data.setUint32(start + OFF_LINE, native.sourceLine(0) + event, true);
    data.setUint8(start + OFF_KIND, event === 1 ? 11 : 12);
    data.setUint8(start + OFF_FLAGS, 1);
    data.setUint32(start + OFF_OWNER, 0xffffffff, true);
  }
  for (let event = 3; event < value.info.event_count; event++) {
    const start = atRec(event);
    data.setUint32(start + OFF_LINE, data.getUint32(start + OFF_LINE, true) + 2, true);
  }
  const admitted = await decodeReplayDisplay(bytes, await rehash(bytes, value));
  assert.equal(admitted.processCount, 2);
  assert.deepEqual(admitted.position(1), admitted.position(0));
  assert.deepEqual(admitted.position(2), admitted.position(1));
  {
    const corrupted = bytes.slice(0);
    new DataView(corrupted).setInt32(atRec(1), um(1.1), true); // retract must not move
    await assert.rejects(
      decodeReplayDisplay(corrupted, await rehash(corrupted, value)),
      ReplayDecodeError,
    );
  }
  for (const [offset, mutation] of [
    [atRec(2) + OFF_E, e8(0.1)], // recovery cannot add deposited filament
    [atRec(1) + OFF_E, e8(0)], // retract must decrease E
  ] as [number, bigint][]) {
    const corrupted = bytes.slice(0);
    new DataView(corrupted).setBigInt64(offset, mutation, true);
    await assert.rejects(
      decodeReplayDisplay(corrupted, await rehash(corrupted, value)),
      ReplayDecodeError,
    );
  }
  for (const role of [8, 9, 10, 13]) {
    const roleBytes = bytes.slice(0);
    new DataView(roleBytes).setUint8(atRec(3) + OFF_KIND, role);
    const decoded = await decodeReplayDisplay(roleBytes, await rehash(roleBytes, value));
    assert.equal(decoded.kind(3), role);
  }
  const countBytes = bytes.slice(0);
  new DataView(countBytes).setUint32(88, 1, true);
  await assert.rejects(
    decodeReplayDisplay(countBytes, await rehash(countBytes, value)),
    ReplayDecodeError,
  );
});

// Compose structural packed-replay cases around native body bytes. This does not assert
// that this composition is a native-verified executable machine program.
async function lifecycleCase(): Promise<{
  bytes: ArrayBuffer;
  descriptor: ReplayDisplayDescriptor;
}> {
  const body = await decodeReplayDisplay(golden, descriptor);
  assert.equal(body.lifecycleCount, 0);
  const bytes = new ArrayBuffer(golden.byteLength + 4 * REC);
  const raw = new Uint8Array(bytes),
    data = new DataView(bytes);
  raw.set(new Uint8Array(golden, 0, REPLAY_HEADER_BYTES));
  raw.set(new Uint8Array(golden, REPLAY_HEADER_BYTES), atRec(2));
  const events = body.eventCount + 4;
  data.setUint32(8, events, true);
  data.setUint32(28, 4, true);
  const record = (event: number, point: number[], e: number, line: number, kind: number) => {
    const start = atRec(event);
    point.forEach((coordinate, axis) => data.setInt32(start + axis * 4, um(coordinate), true));
    data.setBigInt64(start + OFF_E, e8(e), true);
    data.setUint32(start + OFF_FEED, 6_000, true);
    data.setUint32(start + OFF_LINE, line, true);
    data.setUint32(start + OFF_LAYER, 0xffffffff, true);
    data.setUint8(start + OFF_KIND, kind);
    data.setUint8(start + OFF_FLAGS, event === 0 ? 0 : 1);
    data.setUint32(start + OFF_OWNER, 0xffffffff, true);
  };
  record(0, [0, 0, 0.2], 0, 1, 6);
  record(1, [0, 1, 0.2], 1, 2, 7);
  for (let event = 2; event < events - 2; event++) {
    const start = atRec(event);
    data.setBigInt64(start + OFF_E, data.getBigInt64(start + OFF_E, true) + e8(1), true);
    data.setUint32(start + OFF_LINE, data.getUint32(start + OFF_LINE, true) + 2, true);
    data.setUint8(start + OFF_FLAGS, data.getUint8(start + OFF_FLAGS) | 1);
  }
  const last = body.position(body.eventCount - 1),
    clearance = body.boundsMm.max[2] + 1;
  const lastE = body.extrusion(body.eventCount - 1) + 1;
  const lastLine = body.sourceLine(body.eventCount - 1) + 2;
  record(events - 2, [last[0], last[1], clearance], lastE, lastLine + 1, 6);
  record(events - 1, [0, 0, clearance], lastE, lastLine + 2, 6);
  const value = structuredClone(descriptor);
  value.info.event_count = events;
  value.info.lifecycle_count = 4;
  value.resource.size_bytes = String(bytes.byteLength);
  for (let axis = 0; axis < 3; axis++) {
    let min = Infinity,
      max = -Infinity;
    for (let event = 0; event < events; event++) {
      const coordinate = data.getInt32(atRec(event) + axis * 4, true) / 1_000;
      min = Math.min(min, coordinate);
      max = Math.max(max, coordinate);
    }
    value.info.bounds_mm.min[axis] = min;
    value.info.bounds_mm.max[axis] = max;
    data.setFloat64(32 + axis * 8, min, true);
    data.setFloat64(56 + axis * 8, max, true);
  }
  return { bytes, descriptor: await rehash(bytes, value) };
}
test("complete body admits actual stationary startup retraction after lifecycle prime", async () => {
  const complete = await lifecycleCase();
  const before = await decodeReplayDisplay(complete.bytes, complete.descriptor);
  const bytes = new ArrayBuffer(complete.bytes.byteLength + 2 * REC);
  const raw = new Uint8Array(bytes),
    data = new DataView(bytes);
  raw.set(new Uint8Array(complete.bytes, 0, atRec(2)));
  // Lifecycle prime supplies the known XYZ for the first body feeder-only event.
  raw.set(new Uint8Array(complete.bytes, atRec(1), REC), atRec(2));
  data.setBigInt64(atRec(2) + OFF_E, e8(before.extrusion(1) - 0.8), true);
  data.setUint32(atRec(2) + OFF_LAYER, 0, true);
  data.setUint8(atRec(2) + OFF_KIND, 11);
  raw.set(new Uint8Array(complete.bytes, atRec(2), REC), atRec(3));
  data.setBigInt64(atRec(3) + OFF_E, e8(before.extrusion(1) - 0.8), true);
  raw.set(new Uint8Array(complete.bytes, atRec(2), REC), atRec(4));
  data.setUint8(atRec(4) + OFF_KIND, 12);
  raw.set(new Uint8Array(complete.bytes, atRec(3)), atRec(5));
  const value = structuredClone(complete.descriptor);
  value.info.event_count += 2;
  value.info.process_count += 2;
  value.resource.size_bytes = String(bytes.byteLength);
  data.setUint32(8, value.info.event_count, true);
  data.setUint32(88, value.info.process_count, true);
  for (let event = 0; event < value.info.event_count; event++)
    data.setUint32(atRec(event) + OFF_LINE, event + 1, true);
  const admitted = await decodeReplayDisplay(bytes, await rehash(bytes, value));
  assert.deepEqual(
    [2, 3, 4].map((event) => admitted.kind(event)),
    [11, 0, 12],
  );
  assert.deepEqual(admitted.position(2), admitted.position(1));
  assert.deepEqual(admitted.position(4), admitted.position(3));
  assert.equal(admitted.processCount, 2);
  assert.equal(admitted.extrusion(4), admitted.extrusion(1));
  for (const [offset, byte] of [
    [atRec(2) + OFF_FLAGS, 0],
    [atRec(2) + OFF_TOOL, 1],
    [atRec(2) + OFF_KIND, 12],
  ]) {
    const corrupted = bytes.slice(0);
    new DataView(corrupted).setUint8(offset!, byte!);
    await assert.rejects(
      decodeReplayDisplay(corrupted, await rehash(corrupted, value)),
      ReplayDecodeError,
    );
  }
  const moved = bytes.slice(0);
  new DataView(moved).setInt32(atRec(2), um(before.position(1)[0] + 0.1), true);
  await assert.rejects(decodeReplayDisplay(moved, await rehash(moved, value)), ReplayDecodeError);
  const extraRecovery = bytes.slice(0);
  new DataView(extraRecovery).setBigInt64(atRec(4) + OFF_E, e8(before.extrusion(1) + 0.1), true);
  await assert.rejects(
    decodeReplayDisplay(extraRecovery, await rehash(extraRecovery, value)),
    ReplayDecodeError,
  );
});

test("lifecycle events retain unknown start and no object-layer attribution or object counts", async () => {
  const value = await lifecycleCase();
  const replay = await decodeReplayDisplay(value.bytes, value.descriptor);
  assert.equal(replay.lifecycleCount, 4);
  assert.equal(replay.depositionCount, descriptor.info.deposition_count);
  assert.equal(replay.travelCount, descriptor.info.travel_count);
  assert.equal(replay.layerCount, descriptor.info.layer_count);
  assert.equal(replay.eventCount, replay.depositionCount + replay.travelCount + 4);
  assert.equal(replay.knownStart(0), false);
  assert.equal(replay.knownStart(2), true);
  assert.deepEqual(
    [0, 1, replay.eventCount - 2, replay.eventCount - 1].map((event) => replay.kind(event)),
    [6, 7, 6, 6],
  );
  assert.deepEqual(
    [0, 1, replay.eventCount - 2, replay.eventCount - 1].map((event) => replay.layer(event)),
    [0xffffffff, 0xffffffff, 0xffffffff, 0xffffffff],
  );
  assert.deepEqual(replay.boundsMm, value.descriptor.info.bounds_mm);
});

test("lifecycle rejects false layers, misplaced prime, invented homing start, lift/park and count corruption", async () => {
  const value = await lifecycleCase();
  const count = value.descriptor.info.event_count;
  const mutations: ((data: DataView) => void)[] = [
    (data) => data.setUint32(atRec(0) + OFF_LAYER, 0, true),
    (data) => data.setUint32(atRec(2) + OFF_LAYER, 0xffffffff, true),
    (data) => data.setUint8(atRec(0) + OFF_FLAGS, 1),
    (data) => data.setUint8(atRec(1) + OFF_FLAGS, 0),
    (data) => data.setUint8(atRec(1) + OFF_KIND, 6),
    (data) => data.setUint8(atRec(count - 1) + OFF_KIND, 7),
    (data) => data.setBigInt64(atRec(1) + OFF_E, 0n, true),
    (data) => {
      for (let axis = 0; axis < 3; axis++)
        data.setInt32(atRec(1) + axis * 4, data.getInt32(atRec(0) + axis * 4, true), true);
    },
    (data) => data.setBigInt64(atRec(count - 2) + OFF_E, e8(100), true),
    (data) => data.setInt32(atRec(count - 2), um(100), true),
    (data) => data.setInt32(atRec(count - 1) + 8, 0, true),
    (data) => data.setUint32(28, 0, true),
  ];
  for (const mutate of mutations) {
    const bytes = value.bytes.slice(0);
    mutate(new DataView(bytes));
    await assert.rejects(
      decodeReplayDisplay(bytes, await rehash(bytes, value.descriptor)),
      ReplayDecodeError,
    );
  }
  const loose = value.bytes.slice(0);
  const data = new DataView(loose);
  const looseDescriptor = structuredClone(value.descriptor);
  looseDescriptor.info.bounds_mm.min[0] -= 1;
  data.setFloat64(32, looseDescriptor.info.bounds_mm.min[0], true);
  await assert.rejects(
    decodeReplayDisplay(loose, await rehash(loose, looseDescriptor)),
    ReplayDecodeError,
  );
});

test("skin and sparse roles preserve protected object layer and deposition semantics", async () => {
  const body = await decodeReplayDisplay(golden, descriptor);
  let deposition = 1;
  while (body.kind(deposition) === 0) deposition++;
  for (const kind of [3, 4, 5]) {
    const bytes = golden.slice(0),
      data = new DataView(bytes),
      start = atRec(deposition);
    data.setUint8(start + OFF_KIND, kind);
    const replay = await decodeReplayDisplay(bytes, await rehash(bytes));
    assert.equal(replay.kind(deposition), kind);
    assert.equal(replay.depositionCount, body.depositionCount);
    assert.equal(replay.layer(deposition), body.layer(deposition));
    data.setUint32(start + OFF_LAYER, 0xffffffff, true);
    await assert.rejects(decodeReplayDisplay(bytes, await rehash(bytes)), ReplayDecodeError);
  }
});

test("a new object layer must begin with travel after the prior layer deposited", async () => {
  const bytes = golden.slice(0),
    data = new DataView(bytes);
  const body = await decodeReplayDisplay(golden, descriptor);
  let deposition = 1;
  while (body.kind(deposition) === 0) deposition++;
  deposition++;
  while (body.kind(deposition) === 0) deposition++;
  for (let event = deposition; event < body.eventCount; event++)
    data.setUint32(atRec(event) + OFF_LAYER, 1, true);
  data.setUint32(24, 2, true);
  const value = await rehash(bytes);
  value.info.layer_count = 2;
  await assert.rejects(decodeReplayDisplay(bytes, value), ReplayDecodeError);
});

// Wire-admission fixture only: this does not claim native program verification.
async function dualWire(retracted = 1) {
  const rows = [
    [14, 0, 0, 0, 0.2, 0],
    [0, 0, 1, 0, 0.2, 0],
    [15, 0, 2, 0, 0.2, 1],
    [1, 0, 3, 0, 0.2, 2],
    [11, 0, 3, 0, 0.2, retracted],
    [0, 0, 3, 0, 0.4, retracted],
    [14, 1, 13, 0, 0.2, 0],
    [0, 1, 14, 0, 0.2, 0],
    [15, 1, 15, 0, 0.2, 1],
    [1, 1, 16, 0, 0.2, 2],
    [11, 1, 16, 0, 0.2, 1],
    [6, 1, 16, 0, 1, 1],
    [6, 1, 17, 0, 1, 1],
  ];
  const bytes = new ArrayBuffer(REPLAY_HEADER_BYTES + rows.length * REC),
    data = new DataView(bytes);
  data.setUint32(0, 0x524c5053, true);
  data.setUint16(4, 8, true);
  data.setUint16(6, REPLAY_HEADER_BYTES, true);
  for (const [offset, value] of [
    [8, 13],
    [12, REC],
    [16, 4],
    [20, 3],
    [24, 1],
    [28, 2],
    [88, 2],
    [92, 2],
  ])
    data.setUint32(offset!, value!, true);
  const min: [number, number, number] = [0, 0, 0.2],
    max: [number, number, number] = [17, 0, 1];
  for (let axis = 0; axis < 3; axis++) {
    data.setFloat64(32 + axis * 8, min[axis]!, true);
    data.setFloat64(56 + axis * 8, max[axis]!, true);
  }
  rows.forEach(([kind, tool, x, y, z, e], index) => {
    const start = atRec(index),
      associated = kind === 1 || kind === 15;
    data.setInt32(start, um(x!), true);
    data.setInt32(start + 4, um(y!), true);
    data.setInt32(start + 8, um(z!), true);
    data.setBigInt64(start + OFF_E, e8(e!), true);
    data.setUint32(start + OFF_FEED, kind === 14 ? 0 : 6_000, true);
    data.setUint32(start + OFF_LINE, index + 1, true);
    data.setUint16(start + OFF_TOOL, tool!, true);
    data.setUint8(start + OFF_KIND, kind!);
    data.setUint8(start + OFF_FLAGS, (kind === 14 ? 0 : 1) | (associated ? 2 : 0));
    if (associated) {
      data.setUint32(start + OFF_WIDTH, 450_000, true);
      data.setInt32(start + OFF_Z_LO_DELTA, -200_000, true);
      data.setInt32(start + OFF_Z_HI_DELTA, 0, true);
    }
    data.setUint32(start + OFF_OWNER, 0xffffffff, true);
    data.setUint32(start + OFF_LAYER, kind === 6 ? 0xffffffff : 0, true);
  });
  const base = structuredClone(descriptor);
  Object.assign(base.info, {
    schema_version: 8,
    event_count: 13,
    deposition_count: 4,
    travel_count: 3,
    layer_count: 1,
    lifecycle_count: 2,
    process_count: 2,
    tool_epoch_count: 2,
    waste_count: 2,
    bounds_mm: { min, max },
  });
  base.resource.size_bytes = String(bytes.byteLength);
  return { bytes, descriptor: await rehash(bytes, base) };
}

test("SPLR8 epochs establish separate tip frames and explicitly account waste", async () => {
  const wire = await dualWire();
  const replay = await decodeReplayDisplay(wire.bytes, wire.descriptor);
  assert.equal(replay.toolEpochCount, 2);
  assert.equal(replay.wasteCount, 2);
  assert.equal(replay.knownStart(6), false);
  assert.equal(replay.knownStart(7), true);
  assert.equal(replay.activeTool(6), 1);
  assert.equal(replay.association(8)!.regionalOwner, null);
  for (const mutate of [
    (data: DataView) => data.setUint8(atRec(6) + OFF_FLAGS, 1),
    (data: DataView) => data.setUint16(atRec(6) + OFF_TOOL, 0, true),
    (data: DataView) => data.setBigInt64(atRec(6) + OFF_E, e8(1), true),
    (data: DataView) => data.setUint32(atRec(8) + OFF_OWNER, 0, true),
    (data: DataView) => data.setUint8(atRec(8) + OFF_KIND, 1),
    (data: DataView) => data.setUint8(atRec(3) + OFF_KIND, 9),
    (data: DataView) => data.setUint8(atRec(3) + OFF_KIND, 10),
    (data: DataView) => data.setUint8(atRec(3) + OFF_KIND, 13),
    (data: DataView) => data.setUint32(atRec(3) + OFF_LAYER, 1, true),
  ]) {
    const bytes = wire.bytes.slice(0);
    mutate(new DataView(bytes));
    await assert.rejects(
      decodeReplayDisplay(bytes, await rehash(bytes, wire.descriptor)),
      ReplayDecodeError,
    );
  }
});

test("SPLR8 descriptors require exact epoch/waste fields and bounded counters", async () => {
  for (const mutate of [
    (info: Record<string, unknown>) => {
      delete info.tool_epoch_count;
    },
    (info: Record<string, unknown>) => {
      delete info.waste_count;
    },
    (info: Record<string, unknown>) => {
      info.extra = 0;
    },
    (info: Record<string, unknown>) => {
      info.tool_epoch_count = 100001;
    },
    (info: Record<string, unknown>) => {
      info.waste_count = 1;
    },
    (info: Record<string, unknown>) => {
      info.schema_version = 7;
    },
    (info: Record<string, unknown>) => {
      info.deposition_count = 100001;
    },
  ]) {
    const value = structuredClone(descriptor);
    mutate(value.info as unknown as Record<string, unknown>);
    await assert.rejects(decodeReplayDisplay(golden, value), ReplayDecodeError);
  }
});

test("a first outgoing feeder can remain below E0 during its lifted travel", async () => {
  const wire = await dualWire(-0.5);
  const replay = await decodeReplayDisplay(wire.bytes, wire.descriptor);
  assert.equal(replay.kind(4), 11);
  assert.equal(replay.kind(5), 0);
  assert.equal(replay.extrusion(5), -0.5);
  assert.equal(replay.activeTool(5), 0);
  assert.equal(replay.kind(6), 14);
  assert.equal(replay.extrusion(6), 0);
});

test("native fixed-dual recovery rejects one E8 tick of unpaid or excess debt", async () => {
  const native = JSON.parse(
    readFileSync(
      new URL("../../../fixtures/protocol/replay-fixed-dual.json", import.meta.url),
      "utf8",
    ),
  );
  const bytes = Uint8Array.from(Buffer.from(native.data, "hex")).buffer;
  const replay = await decodeReplayDisplay(bytes, native.descriptor);
  const recovery = Array.from({ length: replay.eventCount }, (_, event) => event).find(
    (event) => replay.kind(event) === 12,
  )!;
  assert.notEqual(recovery, undefined);
  for (const delta of [-1n, 1n]) {
    const changed = bytes.slice(0),
      data = new DataView(changed);
    const value = data.getBigInt64(atRec(recovery) + OFF_E, true) + delta;
    for (let event = recovery; event < recovery + 3; event++)
      data.setBigInt64(atRec(event) + OFF_E, value, true);
    await assert.rejects(
      decodeReplayDisplay(changed, await rehash(changed, native.descriptor)),
      ReplayDecodeError,
    );
  }
});

test("native waste-only groups retain both services while the active tool crosses layers", async () => {
  const native = JSON.parse(
    readFileSync(
      new URL("../../../fixtures/protocol/replay-waste-only.json", import.meta.url),
      "utf8",
    ),
  );
  const bytes = Uint8Array.from(Buffer.from(native.data, "hex")).buffer;
  const replay = await decodeReplayDisplay(bytes, native.descriptor);
  let waste = 0,
    epochs = 0,
    model = 0;
  for (let event = 0; event < replay.eventCount; event++) {
    assert.deepEqual(replay.position(event), native.actual_positions[event]);
    const kind = replay.kind(event);
    if (kind === 15) waste++;
    else if (kind === 14) epochs++;
    else if ([1, 2, 3, 4, 5, 8].includes(kind)) {
      model++;
      assert.equal(replay.activeTool(event), 1);
    }
  }
  assert.equal(waste, 4);
  assert.equal(epochs, 3);
  assert.equal(model, 12);
  const recovery = Array.from({ length: replay.eventCount }, (_, event) => event).find(
    (event) => replay.kind(event) === 12,
  )!;
  const changed = bytes.slice(0),
    data = new DataView(changed);
  data.setBigInt64(atRec(recovery) + OFF_E, data.getBigInt64(atRec(recovery) + OFF_E, true) + 1n, true);
  await assert.rejects(
    decodeReplayDisplay(changed, await rehash(changed, native.descriptor)),
    ReplayDecodeError,
  );
});

test("page hashes do not authorize forged visibility spans or ordinal gaps", async () => {
  for (const mutate of [
    (d: ReplayDisplayDescriptor) => {
      d.pages[0]!.bounds_mm.min[0] += 0.01;
    },
    (d: ReplayDisplayDescriptor) => {
      d.pages[0]!.physical_z_mm[0] -= 0.01;
    },
    (d: ReplayDisplayDescriptor) => {
      d.pages[0]!.first_event++;
    },
    (d: ReplayDisplayDescriptor) => {
      d.pages[0]!.event_count--;
    },
    (d: ReplayDisplayDescriptor) => {
      d.pages = [];
    },
  ]) {
    const altered = structuredClone(descriptor);
    mutate(altered);
    await assert.rejects(decodeReplayDisplay(golden, altered), ReplayDecodeError);
  }
});

test("an arc's edges may share its source line, and only depositions may", async () => {
  // Split the golden's first deposition at its midpoint into two records on
  // one source line, as one arc command replays as its planned edges.
  const body = await decodeReplayDisplay(golden, descriptor);
  let deposition = 1;
  while (body.kind(deposition) === 0) deposition++;
  const split = async (line: (previous: number) => number) => {
    const bytes = new ArrayBuffer(golden.byteLength + REC);
    const raw = new Uint8Array(bytes),
      data = new DataView(bytes);
    const at = atRec(deposition);
    raw.set(new Uint8Array(golden, 0, at + REC));
    raw.set(new Uint8Array(golden, at), at + REC);
    const from = body.position(deposition - 1),
      to = body.position(deposition);
    for (let axis = 0; axis < 3; axis++) {
      data.setInt32(at + axis * 4, um((from[axis]! + to[axis]!) / 2), true);
    }
    const e = (body.extrusion(deposition - 1) + body.extrusion(deposition)) / 2;
    data.setBigInt64(at + OFF_E, e8(e), true);
    const end = at + REC;
    data.setUint32(end + OFF_LINE, line(data.getUint32(at + OFF_LINE, true)), true);
    data.setUint32(8, body.eventCount + 1, true);
    data.setUint32(16, data.getUint32(16, true) + 1, true);
    const value = structuredClone(descriptor);
    value.info.event_count += 1;
    value.info.deposition_count += 1;
    value.resource.size_bytes = String(bytes.byteLength);
    return decodeReplayDisplay(bytes, await rehash(bytes, value));
  };
  const arc = await split((line) => line);
  assert.equal(arc.sourceLine(deposition + 1), arc.sourceLine(deposition));
  // Lines still never go back, and a travel never shares its line.
  await assert.rejects(
    split((line) => line - 1),
    ReplayDecodeError,
  );
  const bytes = golden.slice(0);
  const data = new DataView(bytes);
  const at = atRec(deposition);
  data.setUint32(at + OFF_LINE, data.getUint32(at - REC + OFF_LINE, true), true);
  await assert.rejects(decodeReplayDisplay(bytes, await rehash(bytes)), ReplayDecodeError);
});
