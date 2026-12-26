// Merged content is kept apart from stored blobs: what one file holds does not depend on the others.
//
//   node --experimental-strip-types --test test/merged-apart.test.ts

import { test } from "node:test";
import assert from "node:assert/strict";
import { canonicalize, computeOid } from "../src/core/canonical.ts";
import type { Operation, OperationBody } from "../src/objects/types.ts";
import { defaultPolicy } from "../src/reducer/policy.ts";
import { reduce, reduceIncremental, snapshotReduce, type ReduceInput, type ReductionResult } from "../src/reducer/reducer.ts";

const POLICY = defaultPolicy();
const blobs = new Map<string, Buffer>();
const asStored = (text: string) => ({ type: "blob", data: Buffer.from(text).toString("base64"), encoding: "base64" });
const store = (text: string): string => {
  const oid = computeOid("blob", asStored(text));
  blobs.set(oid, Buffer.from(text));
  return oid;
};
/** The text that the oid of `text` is the hash of. */
const hashed = (text: string): string => `blob ${canonicalize(asStored(text))}`;

const op = (n: number, body: OperationBody, deps: Operation[] = []): Operation => {
  const o: Operation = {
    type: "operation", sessionOid: "s", intentOid: "i", actor: { kind: "human", id: "human:h" }, target: { entityKind: "file", entityId: body.path! },
    body, causalDeps: deps.map((d) => d.oid!), declaredPurpose: "p", lamport: n, createdAt: "t",
  };
  return { ...o, oid: computeOid("operation", o as unknown as Record<string, unknown>) };
};
const edit = (n: number, path: string, text: string, base?: string, deps?: Operation[]): Operation =>
  op(n, { kind: "edit_file", path, blobOid: store(text), ...(base ? { baseBlobOid: base } : {}) }, deps);
const input = (ops: Operation[]): ReduceInput => ({ ops, evidence: [], decisions: [], intents: new Map(), policy: POLICY, blobContent: blobs });
/** Like `Repo`, which looks among what was merged first. */
const read = (r: ReductionResult, path: string): string | undefined => {
  const oid = r.tree.get(path);
  return oid === undefined ? undefined : (r.synthBlobs.get(oid) ?? blobs.get(oid))?.toString("utf8");
};
/** Every order of `xs`. */
const orders = <T>(xs: T[]): T[][] => (xs.length < 2 ? [xs] : xs.flatMap((x, i) => orders(xs.toSpliced(i, 1)).map((rest) => [x, ...rest])));

const BASE = store("1\n2\n3");

test("what other files hold does not change a merged file", () => {
  for (const at of [0, 15, 30]) {
    const two = [edit(10, "a", "X\n2\n3", BASE), edit(20, "a", "1\n2\nY", BASE)];
    const others = [hashed("X\n2\n3"), hashed("1\n2\nY"), hashed("1\n2\n3")].map((text, i) => edit(at + i, `z${i}`, text));
    for (const ops of orders([...two, ...others])) {
      const r = reduce(input(ops));
      assert.equal(read(r, "a"), "X\n2\nY");
      assert.equal(read(r, "z0"), hashed("X\n2\n3"));
      assert.equal(r.tree.get("a"), reduce(input(two)).tree.get("a"));
    }
  }
});

test("a file that was put holds the stored blob, and is not listed as merged", () => {
  const put = op(1, { kind: "put_file", path: "p", blobOid: store("X\n2\n3") });
  const other = edit(2, "z", hashed("X\n2\n3"));
  const later = edit(3, "p", "X\n2\nY", put.body.blobOid, [put]);
  for (const ops of orders([put, other])) {
    const r = reduce(input(ops));
    assert.equal(read(r, "p"), "X\n2\n3");
    assert.deepEqual([...r.synthBlobs.keys()], [r.tree.get("z")]);
    assert.notEqual(r.tree.get("z"), r.tree.get("p"));
  }
  for (const ops of orders([put, other, later])) assert.equal(read(reduce(input(ops)), "p"), "X\n2\nY");
});

test("an edit based on a stored blob does not take a merged file for it", () => {
  const stored = store("k\nm");
  const base = store("q\nr");
  const text = hashed("k\nm");
  // Together the first two leave `text`, which is not what the third is based on: they overlap.
  const ops = [edit(1, "a", `${text}\nr`, base), edit(2, "a", "q", base), edit(3, "a", "k\nm\nn", stored)];
  assert.equal(read(reduce(input(ops.slice(0, 2))), "a"), text);
  for (const order of orders(ops)) assert.equal(read(reduce(input(order)), "a"), text);
});

test("an edit based on what a merge left still merges", () => {
  const two = [edit(1, "a", "X\n2\n3", BASE), edit(2, "a", "1\n2\nY", BASE)];
  const merged = reduce(input(two)).tree.get("a")!;
  const ops = [...two, edit(3, "a", "X\n2\nY\nend", merged, two), edit(4, "z", hashed("X\n2\n3"))];
  for (const order of orders(ops)) assert.equal(read(reduce(input(order)), "a"), "X\n2\nY\nend");
});

test("content is told apart from its own kind too", () => {
  // Each is the text behind the oid of the one before.
  const texts = ["1"];
  for (let i = 0; i < 3; i++) texts.push(hashed(texts[i]!));
  const r = reduce(input(texts.map((text, i) => edit(i, `f${i}`, text))));
  assert.equal(new Set(r.tree.values()).size, texts.length);
  texts.forEach((text, i) => assert.equal(read(r, `f${i}`), text));
  for (const oid of r.tree.values()) assert.ok(!blobs.has(oid));
});

test("reducing step by step gives the same", () => {
  const put = op(1, { kind: "put_file", path: "p", blobOid: store("X\n2\n3") });
  const ops = [put, edit(2, "z", hashed("X\n2\n3")), edit(3, "a", "X\n2\n3", BASE), edit(4, "a", "1\n2\nY", BASE)];
  let snap = snapshotReduce(input([put]));
  for (let n = 2; n <= ops.length; n++) {
    snap = reduceIncremental(snap, input(ops.slice(0, n)));
    const full = reduce(input(ops.slice(0, n)));
    assert.equal(snap.result.treeHash, full.treeHash);
    assert.deepEqual([...snap.result.synthBlobs].sort(), [...full.synthBlobs].sort());
    assert.equal(read(snap.result, "p"), "X\n2\n3");
  }
  assert.equal(read(snap.result, "a"), "X\n2\nY");
});
