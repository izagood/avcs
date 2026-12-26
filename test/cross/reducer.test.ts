// TS ↔ Rust 상태 접기 차분 시험 — 같은 입력이면 트리·상태·충돌·자동 결정이 모두 같아야 한다.
//
// 입력은 seed 하나에서 나온다. 매번 같은 seed 묶음에 새로 뽑은 묶음을 더해 돌리고, 어긋나면
// 그 seed 하나만 다시 돌리는 명령을 실패 메시지에 적는다.
//
//   AVCS_CROSS_SEED=<seed> npm run cross        그 seed 만
//   AVCS_CROSS_RUNS=<n>    npm run cross        묶음마다 n 개 (기본 400)
import { test } from "node:test";
import assert from "node:assert/strict";
import { randomInt } from "node:crypto";
import { Buffer } from "node:buffer";
import { canonicalize, computeOid, sha256hex } from "../../src/core/canonical.ts";
import { arbitrateFileConflicts, conflictIdFor, detectFileConflicts, reduce } from "../../src/reducer/reducer.ts";
import type { ReduceInput, ReductionResult } from "../../src/reducer/reducer.ts";
import { MATERIALIZER_VERSION, defaultPolicy } from "../../src/reducer/policy.ts";
import { diffHunks, merge3 } from "../../src/merge/merge3.ts";
import { computeReliability } from "../../src/policy/reliability.ts";
import { ownersFor } from "../../src/policy/owners.ts";
import type { Actor, Decision, Evidence, Intent, Operation, OperationBody, OperationStatus, OwnerRule, Policy, PolicyRule } from "../../src/objects/types.ts";
import { mulberry32, rust } from "./_xcheck.ts";

type Json = Record<string, unknown>;

class Rng {
  float: () => number;
  constructor(seed: number) { this.float = mulberry32(seed); }
  int(n: number): number { return Math.floor(this.float() * n); }
  chance(p: number): boolean { return this.float() < p; }
  pick<T>(xs: readonly T[]): T { return xs[this.int(xs.length)]!; }
  some<T>(xs: readonly T[], p: number): T[] { return xs.filter(() => this.chance(p)); }
  shuffle<T>(xs: readonly T[]): T[] {
    const out = [...xs];
    for (let i = out.length - 1; i > 0; i--) { const j = this.int(i + 1); [out[i], out[j]] = [out[j]!, out[i]!]; }
    return out;
  }
}

const ONE = process.env.AVCS_CROSS_SEED;
const RUNS = Number(process.env.AVCS_CROSS_RUNS ?? 400);
const SEEDS = ONE !== undefined ? [Number(ONE)] : [...Array(RUNS).keys(), ...Array.from({ length: RUNS }, () => randomInt(2 ** 32))];
/** seed 마다 `check` 를 돌린다. 어긋나면 그 seed 로 다시 돌리는 법을 앞에 붙여 던진다. */
async function forEachSeed(check: (rng: Rng) => Promise<void>): Promise<void> {
  for (const seed of SEEDS) {
    try { await check(new Rng(seed)); } catch (e) {
      const err = e as Error;
      err.message = `seed ${seed} — 다시 돌리기: AVCS_CROSS_SEED=${seed} npm run cross\n${err.message}`;
      throw err;
    }
  }
}

// ── 글 ──────────────────────────────────────────────────────────────────────
// 줄 종류가 적어야 같은 줄·겹치는 구간·동점 LCS 가 많이 나온다.
const LINES = ["a", "b", "c", "", "}", "한글", "😀", "\r"];
const text = (r: Rng, max = 9): string => Array.from({ length: r.int(max + 1) }, () => r.pick(LINES)).join("\n");
function mutate(r: Rng, s: string): string {
  const lines = s.split("\n");
  for (let n = 1 + r.int(3); n > 0; n--) lines.splice(r.int(lines.length + 1), r.int(3), ...Array.from({ length: r.int(3) }, () => r.pick([...LINES, `x${r.int(3)}`])));
  return lines.join("\n");
}

test("줄 단위 diff 와 3-way 머지가 같다", async () => {
  let [conflicts, clean] = [0, 0];
  await forEachSeed(async (r) => {
    const base = text(r);
    const variants = Array.from({ length: 1 + r.int(4) }, () => (r.chance(0.1) ? base : r.chance(0.2) ? text(r) : mutate(r, base)));
    if (r.chance(0.05)) variants[0] += "\0";
    assert.deepEqual(await rust("diff", { a: base, b: variants[0] }), diffHunks(base.split("\n"), variants[0]!.split("\n")));
    const first = r.chance(0.5);
    const pick = r.chance(0.5) ? r.int(4) : null;
    const { clean: ok, atomic = false, ...want } = merge3(base, variants, { onConflict: first ? "first" : "base", arbitrate: () => pick });
    const got = await rust<{ conflicts: unknown[] }>("merge3", { base, variants, first, pick });
    assert.deepEqual(got, { ...want, atomic });
    assert.equal(got.conflicts.length === 0, ok);
    if (ok) clean++; else conflicts++;
  });
  if (ONE === undefined) assert.ok(conflicts > 50 && clean > 50, `충돌 ${conflicts} · 깨끗 ${clean}`);
});

// ── 이력 ────────────────────────────────────────────────────────────────────
const ACTORS: Actor[] = [
  { kind: "human", id: "human:h" }, { kind: "human", id: "human:k" }, { kind: "ai_agent", id: "ai:a" },
  { kind: "ai_agent", id: "ai:b" }, { kind: "ci_bot", id: "ci:x" }, { kind: "robot" as "human", id: "robot:r" },
];
// "\uFFFD" 와 "😀" 는 UTF-16 순서와 코드포인트 순서가 갈린다 — treeHash 에 드러난다.
const PATHS = ["a.ts", "b.ts", "src/c.ts", "\uFFFD.ts", "😀.ts"];
const EV_KINDS = ["unit_test", "integration_test", "lint", "custom:smoketest"];
const at = (n: number): string => `2026-01-01T00:00:0${n}.000Z`;

interface History { input: ReduceInput; request: Json; namesMerged: boolean; besideStored: boolean }

function history(r: Rng): History {
  const blobContent = new Map<string, Buffer>();
  // 저장소와 같은 oid 를 쓰는 이력. 원본과 합친 내용이 섞이지 않는지 본다.
  const real = r.chance(0.3);
  const stored: string[] = [];
  let besideStored = false;
  const blob = (b: Buffer | string): string => {
    const bytes = Buffer.from(b as string);
    const object = { type: "blob", data: bytes.toString("base64"), encoding: "base64" };
    const oid = real ? computeOid("blob", object) : `blob_${sha256hex(bytes).slice(0, 32)}`;
    if (real) stored.push(`blob ${canonicalize(object)}`);
    if (!r.chance(0.01)) blobContent.set(oid, bytes); // 가끔 내용이 없는 blob
    return oid;
  };
  const bases = [text(r), text(r)];
  const content = (): string => {
    if (stored.length && r.chance(0.3)) {
      besideStored = true;
      return blob(r.pick(stored) + r.pick(["", "", "\na", "\nb"]));
    }
    const s = r.chance(0.85) ? mutate(r, r.pick(bases)) : text(r);
    if (r.chance(0.03)) return blob(`${s}\0`);
    if (r.chance(0.03)) return blob(Buffer.concat([Buffer.from(s), Buffer.from([0xff, 0xe2, 0x82, 0x0a, 0xf0, 0x9f])]));
    return blob(s);
  };
  const intents = new Map<string, Intent>();
  const texts: string[][] = [[], ["Public API 변경 금지"], ["api: NO BREAK"], ["빠르게"]];
  texts.forEach((constraints, i) => intents.set(`intent_${i}`, {
    type: "intent", oid: `intent_${i}`, title: "t", owner: "human:h", kind: "feature", priority: "normal", constraints,
    ...(r.chance(0.3) ? { constraintKinds: [r.pick(["forbid_public_api_break", "require_tests"] as const)] } : {}),
    successCriteria: [], allowedScopes: [], createdAt: at(0),
  } as Intent));

  // 경로를 적게 쓸수록 다툼이 잦다.
  const paths = PATHS.slice(r.int(3)).slice(0, 1 + r.int(4));
  const linked = r.pick([0.05, 0.25, 0.6]);
  const ops: Operation[] = [];
  const names = r.chance(0.3); // 앞 작업들을 합친 결과를 가리키는 작업이 있는 이력
  let namesMerged = false;
  for (let n = 1 + r.int(14), i = 0; i < n; i++) {
    const kind = r.pick(["put_file", "edit_file", "edit_file", "edit_file", "rename_file", "delete_file", "note"] as const);
    const path = r.pick(paths);
    let body: OperationBody = { kind };
    if (kind === "put_file") body = { kind, path, blobOid: content() };
    if (kind === "edit_file") body = { kind, path, blobOid: content(), ...(r.chance(0.9) ? { baseBlobOid: blob(r.pick(bases)) } : {}) };
    if (kind === "delete_file") body = { kind, path };
    if (kind === "rename_file") body = { kind, fromPath: path, path: r.pick(PATHS) };
    if (names && body.blobOid && r.chance(0.5)) {
      const upTo = r.some(ops, 0.8);
      const merged = [...reduce({ ops: upTo, evidence: [], decisions: [], intents, policy: defaultPolicy(), blobContent }).synthBlobs];
      if (merged.length) {
        const [oid, bytes] = r.pick(merged);
        if (r.chance(0.3)) blobContent.set(oid, bytes); // 저장소에는 있을 수도, 없을 수도 있다
        if (kind === "edit_file" && r.chance(0.6)) body.baseBlobOid = oid; else body.blobOid = oid;
        namesMerged = true;
      }
    }
    if (r.chance(0.03)) delete body.path; // target 으로 떨어지는 길
    if (r.chance(0.02)) body.path = "";
    const twin = ops.length && r.chance(0.08) ? r.pick(ops) : null; // 같은 효과를 두 번
    // 앞 작업의 목록이 똑같은 작업이 흔하다 — Rust 는 그런 작업들의 조상을 한 번만 구한다.
    const same = ops.length > 0 && r.chance(0.4);
    const deps = same ? [...r.pick(ops).causalDeps] : r.some(ops, linked).map((o) => o.oid as string);
    if (!same && r.chance(0.05)) deps.push("operation_missing");
    const op: Operation = {
      type: "operation", sessionOid: "session_s", intentOid: `intent_${r.int(5)}`, actor: r.pick(ACTORS),
      target: { entityKind: "file", entityId: path }, body: twin ? twin.body : body, causalDeps: deps, declaredPurpose: `p${i}`,
      ...(r.chance(0.35) ? { effects: { ...(r.chance(0.6) ? { changesBehavior: r.chance(0.7) } : {}), ...(r.chance(0.3) ? { breaksPublicApi: r.chance(0.7) } : {}) } } : {}),
      // 인과와 어긋난 lamport 도 섞는다 — 상대가 적은 값일 뿐이다.
      lamport: r.chance(0.8) ? i : r.int(n), createdAt: at(0),
    };
    op.oid = computeOid("operation", op as unknown as Json);
    if (!ops.some((o) => o.oid === op.oid)) ops.push(op);
  }
  const oids = [...ops.map((o) => o.oid as string), "operation_missing"];

  const evidence: Evidence[] = Array.from({ length: r.int(8) }, (_, i) => ({
    type: "evidence", oid: `evidence_${i}`, forOps: r.some(oids, 0.3), kind: r.pick(EV_KINDS) as Evidence["kind"],
    result: r.pick(["pass", "pass", "fail", "partial"] as const), producedBy: r.pick(ACTORS), createdAt: at(r.int(3)),
    ...(r.chance(0.15) ? { fromUntrustedRunner: r.chance(0.8) } : {}),
  }));
  const decisions: Decision[] = Array.from({ length: r.pick([0, 0, 1, 3, 5]) }, (_, i) => ({
    type: "decision", oid: `decision_${i}`, conflictId: "c", chosenOps: r.some(oids, 0.15), rejectedOps: r.some(oids, 0.15),
    reason: "r", decidedBy: r.pick(ACTORS), createdAt: at(r.int(3)),
  }));

  const policy: Policy = defaultPolicy();
  policy.createdAt = at(0);
  if (r.chance(0.5)) {
    policy.actorTrust = r.shuffle(["ai_agent", "ci_bot", "human"] as const).slice(r.int(3));
    policy.rules = Array.from({ length: r.int(5) }, (_, i): PolicyRule => ({
      name: `r${i}`,
      when: {
        ...(r.chance(0.3) ? { opKind: r.pick(["note", "edit_file", "put_file"] as const) } : {}),
        ...(r.chance(0.3) ? { changesBehavior: r.chance(0.5) } : {}), ...(r.chance(0.2) ? { breaksPublicApi: r.chance(0.5) } : {}),
        ...(r.chance(0.3) ? { onConflict: r.chance(0.7) } : {}),
      },
      effect: r.pick<PolicyRule["effect"]>([
        { type: "require_human" }, { type: "require_evidence", evidence: "unit_test", result: "pass" },
        { type: "require_evidence", evidence: "custom:smoketest", result: "fail" }, { type: "priority", weight: r.pick([-50, 50, 0.5, 100]) },
        { type: "prefer_actor", kind: r.pick(["human", "ai_agent"] as const) },
      ]),
    }));
  }
  if (r.chance(0.5)) policy.owners = owners(r);
  const authority = new Map(r.some(ACTORS, 0.5).map((a) => [a.id, r.int(5)]));
  const materializeStatuses: OperationStatus[] = r.chance(0.8) ? ["accepted"] : r.some(["accepted", "needs_decision", "superseded", "proposed", "rejected"], 0.6);
  const input: ReduceInput = {
    ops: r.shuffle(ops), evidence: r.shuffle(evidence), decisions: r.shuffle(decisions), intents, policy, materializeStatuses, blobContent, authority,
    reliability: computeReliability(ops, evidence, decisions),
  };
  return {
    input,
    namesMerged,
    besideStored,
    request: {
      // Rust 에는 또 다른 순서로 준다 — 결과가 받은 순서에 매이지 않아야 한다.
      ops: r.shuffle(ops), evidence: r.shuffle(evidence), decisions: r.shuffle(decisions), intents: Object.fromEntries(intents), policy,
      project: materializeStatuses, blobs: Object.fromEntries([...blobContent].map(([k, v]) => [k, v.toString("hex")])), authority: Object.fromEntries(authority),
    },
  };
}

function owners(r: Rng): OwnerRule[] {
  const scopes = ["file:*", "file:src/", "file:src/*", "file:a.ts", "file:a.ts**", "symbol:src/c.ts#f", "file:😀*", "*", ""];
  return r.some(scopes, 0.4).map((scope) => ({ scope, owners: r.some(ACTORS, 0.5).map((a) => a.id) }));
}

const plain = (x: unknown): unknown => JSON.parse(JSON.stringify(x));
const show = (x: ReductionResult): unknown => plain({
  tree: Object.fromEntries(x.tree), treeHash: x.treeHash, statuses: Object.fromEntries(x.statuses), conflicts: x.conflicts,
  autoDecisions: x.autoDecisions, headOps: x.headOps, blockedReasons: Object.fromEntries(x.blockedReasons),
  synthBlobs: Object.fromEntries([...x.synthBlobs].map(([k, v]) => [k, v.toString("hex")])),
});

/** `Repo` 가 `reduce` 뒤에 하는 일 — 겹친 편집을 찾아 정책이 못 가른 것만 충돌로 올린다. */
function materializeTs(input: ReduceInput): { result: ReductionResult; files: unknown } {
  const pass1 = reduce(input);
  const canonical = [...input.ops].sort((a, b) => a.lamport - b.lamport || (a.oid! < b.oid! ? -1 : 1));
  const { remaining, decisions } = arbitrateFileConflicts(detectFileConflicts(canonical, pass1, input.blobContent!), input);
  const conflicts = remaining.map((fc) => ({
    id: conflictIdFor(`file:${fc.file}`), key: `file:${fc.file}`, kind: "needs_human" as const, recommendedOp: null,
    reason: `concurrent edits to ${fc.file} overlap on ${fc.regions.length} line range(s) — a human/policy must choose`,
    options: fc.ops.map((opOid) => ({ opOid, actor: "", purpose: "overlapping concurrent edit", evidence: [], score: 0, blocked: false, requiresHuman: true })),
  }));
  return {
    result: { ...pass1, conflicts: [...pass1.conflicts, ...conflicts], autoDecisions: [...pass1.autoDecisions, ...decisions] },
    files: plain(remaining),
  };
}

test("무작위 이력을 접은 결과가 같다 — 트리·상태·충돌·자동 결정·막힌 까닭", async () => {
  const seen: Record<string, number> = {};
  const count = (what: string, n: number): void => { seen[what] = (seen[what] ?? 0) + (n ? 1 : 0); };
  await forEachSeed(async (r) => {
    const { input, request, namesMerged, besideStored } = history(r);
    const got = await rust<Json>("reduce", request);
    const reduced = reduce(input);
    assert.deepEqual(got.reliability, Object.fromEntries(input.reliability!));
    assert.deepEqual(got.reduced, show(reduced));
    const full = materializeTs(input);
    assert.deepEqual(got.materialized, show(full.result));
    assert.deepEqual(got.fileConflicts, full.files);

    for (const s of new Set(reduced.statuses.values())) count(s, 1);
    const lists = input.ops.filter((o) => o.causalDeps.length).map((o) => o.causalDeps.join());
    count("같은 목록", lists.length - new Set(lists).size);
    count("합친 파일", reduced.synthBlobs.size);
    count("합친 결과를 가리킴", Number(namesMerged));
    count("원본 곁의 내용", Number(besideStored));
    count("충돌", reduced.conflicts.length);
    count("자동 결정", reduced.autoDecisions.length);
    count("막힘", reduced.blockedReasons.size);
    count("겹친 편집", (full.files as unknown[]).length);
    count("구간 결정", full.result.autoDecisions.filter((d) => d.region).length);
    count("소유자", reduced.conflicts.filter((c) => c.requiredOwners).length);
    count("이름 변경", input.ops.filter((o) => o.body.kind === "rename_file" && reduced.statuses.get(o.oid!) === "accepted").length);
  });
  // 생성기가 약해져 아무것도 안 재는 시험이 되지 않게, 갈래마다 실제로 나왔는지 본다.
  if (ONE === undefined)
    for (const what of ["accepted", "rejected", "superseded", "needs_decision", "같은 목록", "합친 파일", "합친 결과를 가리킴", "원본 곁의 내용", "충돌", "자동 결정", "막힘", "겹친 편집", "구간 결정", "소유자", "이름 변경"])
      assert.ok((seen[what] ?? 0) >= SEEDS.length / 100, `「${what}」 이 거의 나오지 않았다: ${JSON.stringify(seen)}`);
});

test("소유자 규칙과 기본 정책이 같다", async () => {
  await forEachSeed(async (r) => {
    const rules = owners(r);
    const key = r.pick(["file:a.ts", "file:src/c.ts", "symbol:src/c.ts#f", "symbol:a.ts", "file:😀.ts", "op:x", ""]);
    assert.deepEqual(await rust("owners", { key, rules }), ownersFor(key, rules));
  });
  assert.deepEqual(await rust("defaultPolicy", { createdAt: at(0) }), { ...defaultPolicy(), createdAt: at(0) });
});

test("모르는 종류의 작업이 있으면 두 구현 모두 접지 않는다", async () => {
  const { input, request } = history(new Rng(1));
  const odd = { ...input.ops[0]!, oid: "operation_odd", body: { kind: "teleport_file" } } as unknown as Operation;
  assert.throws(() => reduce({ ...input, ops: [...input.ops, odd] }));
  await assert.rejects(rust("reduce", { ...request, ops: [...input.ops, odd] }), /unknown kind teleport_file/);
});

test("알고리즘 버전 표지가 같다", async () => {
  assert.equal(await rust("materializerVersion"), MATERIALIZER_VERSION);
});
