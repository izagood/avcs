// TS ↔ Rust 뷰 접기 차분 시험 — 같은 저장소의 같은 뷰는 트리·상태·충돌이 모두 같아야 한다.
//
// 저장소를 TS 로 만들고 두 구현으로 연다. 라인·워크스페이스·필터·덜 온 이력·격리를 섞는다.
//
//   AVCS_CROSS_SEED=<seed> npm run cross        그 seed 만
//   AVCS_CROSS_RUNS=<n>    npm run cross        묶음마다 n 개 (여기서는 그 1/10)
import { after, test } from "node:test";
import assert from "node:assert/strict";
import { randomInt } from "node:crypto";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { computeOid } from "../../reference/src/core/canonical.ts";
import { generateKeypair, signMessage } from "../../reference/src/core/identity.ts";
import { Repo } from "../../reference/src/api/repo.ts";
import { defaultPolicy } from "../../reference/src/reducer/policy.ts";
import type { ReductionResult } from "../../reference/src/reducer/reducer.ts";
import type { Actor, AnyObject, OperationBody, OperationStatus, RoleName, ViewQuery } from "../../reference/src/objects/types.ts";
import { mulberry32, rust } from "./_xcheck.ts";

type Json = Record<string, unknown>;

const ONE = process.env.AVCS_CROSS_SEED;
const RUNS = Math.ceil(Number(process.env.AVCS_CROSS_RUNS ?? 400) / 10);
const SEEDS = ONE !== undefined ? [Number(ONE)] : [...Array(RUNS).keys(), ...Array.from({ length: RUNS }, () => randomInt(2 ** 32))];

const scratch = await mkdtemp(join(tmpdir(), "avcs-cross-repo-"));
after(() => rm(scratch, { recursive: true, force: true }));

const plain = (x: unknown): unknown => JSON.parse(JSON.stringify(x));
const show = (x: ReductionResult): unknown => plain({
  tree: Object.fromEntries(x.tree), treeHash: x.treeHash, statuses: Object.fromEntries(x.statuses), conflicts: x.conflicts,
  autoDecisions: x.autoDecisions, headOps: x.headOps, blockedReasons: Object.fromEntries(x.blockedReasons),
  synthBlobs: Object.fromEntries([...x.synthBlobs].map(([k, v]) => [k, v.toString("hex")])),
});

const root = { keyId: "root", ...generateKeypair() };
const PEOPLE: { actor: Actor; role: RoleName | null; key: { publicKey: string; privateKey: string } }[] = [
  { actor: { kind: "ai_agent", id: "ai:a" }, role: "proposer", key: generateKeypair() },
  { actor: { kind: "ai_agent", id: "ai:b" }, role: "proposer", key: generateKeypair() },
  { actor: { kind: "human", id: "human:h" }, role: "maintainer", key: generateKeypair() },
  { actor: { kind: "human", id: "human:k" }, role: "reviewer", key: generateKeypair() },
  { actor: { kind: "ci_bot", id: "ci:x" }, role: "proposer", key: generateKeypair() },
  { actor: { kind: "human", id: "human:out" }, role: null, key: generateKeypair() }, // 멤버가 아니다
];
const at = (n: number): string => `2026-01-01T00:00:${String(n).padStart(2, "0")}.000Z`;

/** 무작위 저장소 하나. `governed` 면 멤버십이 있고 모두 자기 키로 서명한다. */
async function build(seed: number, dir: string): Promise<{ repo: Repo; governed: boolean; views: string[] }> {
  const float = mulberry32(seed);
  const int = (n: number): number => Math.floor(float() * n);
  const chance = (p: number): boolean => float() < p;
  const pick = <T,>(xs: readonly T[]): T => xs[int(xs.length)]!;
  const some = <T,>(xs: readonly T[], p: number): T[] => xs.filter(() => chance(p));

  const repo = await Repo.init(dir);
  const governed = chance(0.6);
  if (governed) {
    for (const p of PEOPLE) if (p.role) await repo.registerMembership({ actorId: p.actor.id, publicKey: p.key.publicKey, role: p.role, actorKind: p.actor.kind, root });
    await repo.setPolicy({ ...defaultPolicy(), requireSignedEvidence: true, requireSignedDecisions: true });
  }
  const put = async (obj: Json, by?: (typeof PEOPLE)[number]): Promise<string> => {
    if (governed && by) {
      const oid = computeOid(obj.type as string, obj);
      obj = { ...obj, sig: { keyId: by.actor.id, alg: "ed25519", sig: signMessage(by.key.privateKey, oid) } };
    }
    return repo.store.put(obj as unknown as AnyObject);
  };
  const members = PEOPLE.filter((p) => p.role);
  const reviewers = PEOPLE.filter((p) => p.role === "maintainer" || p.role === "reviewer");

  // createIntent 는 지금 시각을 적어서, 같은 seed 라도 작업의 oid 가 달라진다.
  const intent = (title: string, constraints: string[]): Promise<string> =>
    repo.store.put({ type: "intent", title, owner: "human:h", kind: "feature", priority: "normal", constraints, successCriteria: [], allowedScopes: [], createdAt: at(0) });
  const intents = [await intent("one", []), await intent("two", ["public API: no break"])];
  const lines = ["main", "side"];
  const spaces = ["w1", "w2"];
  const base = "a\nb\nc\nd\ne";
  const edited = (): string => { const l = base.split("\n"); l[chance(0.7) ? 1 : int(l.length)] = `x${int(5)}`; return l.join("\n"); };
  const baseBlob = await repo.putBlob(base);
  const ops: string[] = [];
  const lineOf = new Map<string, string>();
  const author = new Map<string, string>();
  const lists: string[][] = [];
  const linked = pick([0.05, 0.4]);
  const operate = async (n: number): Promise<void> => {
    for (; n > 0; n--) {
      const kind = chance(0.75) ? "edit_file" : pick(["put_file", "delete_file", "rename_file"] as const);
      const path = pick(["a.ts", "a.ts", "b.ts"]);
      let body: OperationBody = { kind, path };
      if (kind === "put_file") body = { kind, path, blobOid: chance(0.5) ? baseBlob : await repo.putBlob(edited()) };
      if (kind === "edit_file") body = { kind, path, baseBlobOid: baseBlob, blobOid: await repo.putBlob(edited()) };
      if (kind === "rename_file") body = { kind, fromPath: path, path: "c.ts" };
      const by = pick(PEOPLE);
      const same = lists.length > 0 && chance(0.4); // 앞 작업의 목록이 다른 작업과 똑같다
      const deps = same ? pick(lists) : some(ops, linked);
      if (!same && chance(0.08)) deps.push(`operation_${"0".repeat(31)}${int(10)}`); // 아직 오지 않은 작업
      lists.push(deps);
      const line = pick(["main", "main", ...lines]);
      const oid = await put({
        type: "operation", sessionOid: pick(["session_1", "session_2"]), intentOid: pick(intents), actor: by.actor,
        target: { entityKind: "file", entityId: path }, body, causalDeps: deps, declaredPurpose: `p${ops.length}`,
        ...(chance(0.3) ? { effects: { changesBehavior: chance(0.7), breaksPublicApi: chance(0.3) } } : {}),
        ...(line === "main" ? {} : { line }), ...(chance(0.25) ? { workspace: pick(spaces) } : {}),
        lamport: ops.length + 1, createdAt: at(ops.length),
      }, by);
      ops.push(oid);
      lineOf.set(oid, line);
      author.set(oid, by.actor.id);
    }
  };
  await operate(1 + int(6));
  await repo.createLine("side", "main");
  await operate(int(8));
  if (chance(0.5)) await repo.landWorkspace("w1");

  for (let n = int(6), i = 0; i < n; i++) {
    const by = pick(members);
    // 자기 작업에 스스로 낸 증거는 넣지 않는다
    const mine = some(ops, 0.4).filter((o) => author.get(o) !== by.actor.id);
    const kind = pick(["unit_test", "lint"]), result = pick(["pass", "pass", "fail"]);
    // 멤버가 있으면 승격하는 사람의 pass 도 넣지 않는다. Rust 는 그것을 세지 않는다 (crates/README.md)
    const forOps = mine.filter((o) => !(governed && result === "pass" && by.actor.id === "human:k" && author.get(o) === "human:out"));
    await put({ type: "evidence", forOps, kind, result, producedBy: by.actor, createdAt: at(i) }, by);
  }
  for (let n = int(3), i = 0; i < n; i++) {
    const by = pick(reviewers);
    const chosen = some(ops, 0.2);
    await put({ type: "decision", conflictId: "c", chosenOps: chosen, rejectedOps: some(ops, 0.1).filter((o) => !chosen.includes(o)), reason: "r", decidedBy: by.actor, createdAt: at(i) }, by);
  }
  const outside = ops.filter((o) => author.get(o) === "human:out");
  if (chance(0.5)) await put({ type: "promotion", ops: some(outside, 0.5), by: "human:k", createdAt: at(0) }, reviewers.find((p) => p.actor.id === "human:k"));

  const query: ViewQuery = {
    includeStatuses: chance(0.6) ? ["accepted"] : ["accepted", "needs_decision"] as OperationStatus[],
    ...(chance(0.4) ? { intentOids: some(intents, 0.6) } : {}), ...(chance(0.4) ? { sessionOids: some(["session_1", "session_2"], 0.6) } : {}),
    ...(chance(0.4) ? { excludeOps: some(ops, 0.2) } : {}), ...(chance(0.4) ? { line: "side" } : {}),
  };
  // 같은 줄을 서로 다르게 고친 짝. 위의 무작위 작업만으로는 「겹친 편집」이 드물다
  if (chance(0.2)) {
    const by = PEOPLE[2]!;
    for (const text of ["y1", "y2"]) await put({
      type: "operation", sessionOid: "session_1", intentOid: intents[0]!, actor: by.actor, target: { entityKind: "file", entityId: "d.ts" },
      body: { kind: "edit_file", path: "d.ts", baseBlobOid: baseBlob, blobOid: await repo.putBlob(base.replace("b", text)) },
      causalDeps: [], declaredPurpose: text, lamport: ops.length + 1, createdAt: at(ops.length),
    }, by);
  }
  await repo.createView("picked", query);
  if (chance(0.3)) await repo.store.pack();
  return { repo, governed, views: ["main", "side", "picked"] };
}

test("같은 저장소의 뷰를 접은 결과가 같다", async () => {
  const seen: Record<string, number> = {};
  const check = async (seed: number): Promise<void> => {
    const dir = join(scratch, `${seed}`);
    const { governed, views } = await build(seed, dir);
    const roots = governed ? [root.publicKey] : [];
    for (const view of views) for (const workspace of [undefined, "w2"]) {
      const want = await (await Repo.open(dir)).materialize(view, { workspace });
      const got = await rust<{ result: Json; fileConflicts: unknown; pending: string[]; untrusted: number }>("view", { dir, view, workspace, roots });
      const what = `seed ${seed} · ${view} · ${workspace} — 다시 돌리기: AVCS_CROSS_SEED=${seed} npm run cross`;
      assert.deepEqual(got.result, show(want), what);
      assert.deepEqual(got.fileConflicts, plain(want.fileConflicts), what);
      assert.equal(got.untrusted, want.untrustedEvidence, what);
      for (const s of new Set(want.statuses.values())) seen[s] = (seen[s] ?? 0) + 1;
      for (const [k, on] of Object.entries({ "덜 옴": got.pending.length, "충돌": want.conflicts.length, "겹친 편집": want.fileConflicts.length })) if (on) seen[k] = (seen[k] ?? 0) + 1;
    }
    await rm(dir, { recursive: true, force: true });
  };
  // 저장소마다 따로이므로 여덟 개씩 함께 돌린다.
  for (let i = 0; i < SEEDS.length; i += 8) await Promise.all(SEEDS.slice(i, i + 8).map(check));
  if (ONE === undefined)
    for (const what of ["accepted", "rejected", "superseded", "needs_decision", "quarantined", "덜 옴", "충돌", "겹친 편집"])
      assert.ok((seen[what] ?? 0) >= SEEDS.length / 20, `「${what}」 이 거의 나오지 않았다: ${JSON.stringify(seen)}`);
});

/** 큰 파일 `f` 를 여럿이 같은 바탕에서 고친 저장소. `rounds` 는 바퀴마다 그때의 글을 받아 저마다의 글을 낸다. */
async function edited(dir: string, base: string, rounds: ((now: string) => string[])[], people = PEOPLE.slice(0, 5)): Promise<Repo> {
  const repo = await Repo.init(dir);
  const intentOid = await repo.store.put({ type: "intent", title: "t", owner: "human:h", kind: "feature", priority: "normal", constraints: [], successCriteria: [], allowedScopes: [], createdAt: at(0) });
  let n = 0, now = base;
  const put = async (body: OperationBody, causalDeps: string[]): Promise<string> => {
    const { actor } = people[n % people.length]!;
    return repo.store.put({
      type: "operation", sessionOid: "session_1", intentOid, actor, target: { entityKind: "file", entityId: "f" }, body, causalDeps, declaredPurpose: `p${n}`, lamport: ++n, createdAt: at(n),
    } as unknown as AnyObject);
  };
  let baseBlobOid = await repo.putBlob(base);
  let heads = [await put({ kind: "put_file", path: "f", blobOid: baseBlobOid }, [])];
  for (const [i, round] of rounds.entries()) {
    const made: string[] = [];
    for (const text of round(now)) made.push(await put({ kind: "edit_file", path: "f", baseBlobOid, blobOid: await repo.putBlob(text) }, heads));
    heads = made;
    if (i === rounds.length - 1) break;
    const { tree, synthBlobs } = await repo.materialize("main"), oid = tree.get("f")!;
    now = (synthBlobs.get(oid) ?? await repo.readBlob(oid)).toString("utf8");
    baseBlobOid = await repo.putBlob(now);
  }
  return repo;
}

const same = async (repo: Repo, dir: string, what: string): Promise<number> => {
  const want = await repo.materialize("main");
  const got = await rust<{ result: Json; fileConflicts: unknown }>("view", { dir, view: "main", roots: [] });
  assert.deepEqual(got.result, show(want), what);
  assert.deepEqual(got.fileConflicts, plain(want.fileConflicts), what);
  await rm(dir, { recursive: true, force: true });
  return want.fileConflicts.length + want.autoDecisions.length;
};
const numbered = (n: number, what: string): string[] => Array.from({ length: n }, (_, i) => `${what} ${i}`);

test("거의 다 새로 쓴 편집과 그 안의 한 줄을 고친 편집을 같게 합친다", async () => {
  for (const [n, more] of [[5_000, 4_000], [20_000, 8_000]] as const) for (const first of [true, false]) {
    const dir = join(scratch, `rewritten-${n}-${first}`), base = numbered(n, "line");
    const rewritten = [...base.slice(0, 50), ...base.slice(-50), ...numbered(more, "more")].join("\n");
    const line = base.with(n / 2, "one").join("\n");
    const repo = await edited(dir, base.join("\n"), [() => (first ? [rewritten, line] : [line, rewritten])], PEOPLE.slice(0, 2));
    assert.equal(await same(repo, dir, dir), 1);
  }
});

test("큰 파일을 크게 고친 것과 작게 고친 것을 같게 합친다", async () => {
  // TS 의 비교가 줄 수의 곱만큼 걸려서 조금만 돌린다.
  const seeds = ONE !== undefined ? SEEDS : SEEDS.filter((_, i) => i % 5 === 0);
  let overlapped = 0;
  const check = async (seed: number): Promise<void> => {
    const float = mulberry32(seed), int = (n: number): number => Math.floor(float() * n), chance = (p: number): boolean => float() < p;
    const rewrite = (l: string[], k: string): string[] => {
      const from = int(l.length / 3), gone = l.splice(from, int(l.length - from));
      const more = numbered([50, 800, 2_500][int(3)]!, `${k}${chance(0.3) ? " wide".repeat(20) : ""}`);
      l.splice(chance(0.5) ? l.length : 0, 0, ...more, ...(chance(0.3) ? gone.slice(0, 1_000) : []));
      return l;
    };
    let k = 0;
    const round = (now: string): string[] => Array.from({ length: 2 + int(3) }, () => {
      const l = now.split("\n");
      if (chance(0.4)) return rewrite(l, `more ${++k}`).join("\n");
      for (let c = 1 + int(3); c > 0; c--) l[int(l.length)] = `own ${++k}`;
      return l.join("\n");
    });
    const dir = join(scratch, `large-${seed}`), base = numbered([300, 1_000, 2_500][int(3)]!, "line").join("\n");
    const repo = await edited(dir, base, Array.from({ length: 1 + int(2) }, () => round));
    if (await same(repo, dir, `seed ${seed} — 다시 돌리기: AVCS_CROSS_SEED=${seed} npm run cross`)) overlapped++;
  };
  await Promise.all(seeds.map(check));
  if (ONE === undefined) assert.ok(overlapped >= seeds.length / 4, `겹친 것이 ${overlapped}개뿐이다`);
});

test("없는 뷰는 두 구현 모두 모른다고 답한다", async () => {
  const dir = join(scratch, "none");
  const repo = await Repo.init(dir);
  await assert.rejects(repo.materialize("nope"), /no such view/);
  await assert.rejects(rust("view", { dir, view: "nope", roots: [] }), /no such view/);
});
