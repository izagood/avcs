// TS ↔ Rust finalize 차분 시험 — 같은 저장소에 같은 요청을 하면 통과와 거절이 같아야 한다.
//
// 저장소를 TS 로 만들고, 요청마다 그 사본에 Rust 로 먼저 물은 뒤 원본에 TS 로 묻는다.
// Rust 가 일부러 더 엄하게 보는 것은 crates/README.md 에 적었고 여기서는 만들지 않는다.
//
//   AVCS_CROSS_SEED=<seed> npm run cross        그 seed 만
//   AVCS_CROSS_RUNS=<n>    npm run cross        묶음마다 n 개 (여기서는 그 1/10)
import { after, test } from "node:test";
import assert from "node:assert/strict";
import { randomInt } from "node:crypto";
import { cp, mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { computeOid } from "../../src/core/canonical.ts";
import { generateKeypair, signMessage } from "../../src/core/identity.ts";
import { Repo } from "../../src/api/repo.ts";
import { defaultPolicy } from "../../src/reducer/policy.ts";
import type { Actor, AnyObject, Checkpoint, EvidenceKind, Operation, RoleName } from "../../src/objects/types.ts";
import { mulberry32, rust } from "./_xcheck.ts";

const ONE = process.env.AVCS_CROSS_SEED;
const RUNS = Math.ceil(Number(process.env.AVCS_CROSS_RUNS ?? 400) / 10);
const SEEDS = ONE !== undefined ? [Number(ONE)] : [...Array(RUNS).keys(), ...Array.from({ length: RUNS }, () => randomInt(2 ** 32))];

const scratch = await mkdtemp(join(tmpdir(), "avcs-cross-finalize-"));
after(() => rm(scratch, { recursive: true, force: true }));

const root = { keyId: "root", ...generateKeypair() };
type Person = { actor: Actor; role: RoleName | null; key: { publicKey: string; privateKey: string } };
const person = (kind: Actor["kind"], id: string, role: RoleName | null): Person => ({ actor: { kind, id }, role, key: generateKeypair() });
const AUTHORS = [person("ai_agent", "ai:a", "proposer"), person("human", "human:b", "proposer")];
const CI = person("ci_bot", "ci:x", "proposer");
const OUTSIDER = person("human", "human:out", null); // 멤버가 아니다
const REVIEWERS = [person("human", "human:r", "reviewer"), person("human", "human:s", "reviewer"), person("human", "human:m", "maintainer"), person("human", "human:z", "admin")];
const PROMOTER = person("human", "human:p", "reviewer"); // 승격만 한다
const PEOPLE = [...AUTHORS, CI, OUTSIDER, ...REVIEWERS];
const at = (n: number): string => new Date(Date.UTC(2026, 0, 1) + n * 1000).toISOString();

/** 체크포인트에서 거슬러 올라간 모든 작업. */
const historyOf = async (repo: Repo, checkpoint: string): Promise<Set<string>> => {
  const history = new Set<string>();
  for (const todo = [...(await repo.store.get<Checkpoint>(checkpoint)).headOps]; todo.length; ) {
    const oid = todo.pop()!;
    if (history.has(oid)) continue;
    history.add(oid);
    todo.push(...(await repo.store.get<Operation>(oid)).causalDeps);
  }
  return history;
};

type Answer = { finalized: boolean; code?: string; reason?: string };

test("같은 요청에 같은 답을 한다", async () => {
  const seen: Record<string, number> = {};
  const causes: Record<string, number> = {};
  const check = async (seed: number): Promise<void> => {
    const float = mulberry32(seed);
    const int = (n: number): number => Math.floor(float() * n);
    const chance = (p: number): boolean => float() < p;
    const pick = <T,>(xs: readonly T[]): T => xs[int(xs.length)]!;
    const some = <T,>(xs: readonly T[], p: number): T[] => xs.filter(() => chance(p));

    const dir = join(scratch, `${seed}`);
    const repo = await Repo.init(dir);
    const governed = chance(0.85);
    if (governed) {
      for (const p of [...PEOPLE, PROMOTER]) if (p.role) await repo.registerMembership({ actorId: p.actor.id, publicKey: p.key.publicKey, role: p.role, actorKind: p.actor.kind, root });
      await repo.setPolicy({ ...defaultPolicy(), requireSignedEvidence: true, requireSignedDecisions: true });
    }
    let clock = 0;
    const put = async (obj: Record<string, unknown>, by: Person): Promise<string> => {
      obj = { ...obj, createdAt: at(clock++) };
      if (governed) obj = { ...obj, sig: { keyId: by.actor.id, alg: "ed25519", sig: signMessage(by.key.privateKey, computeOid(obj.type as string, obj)) } };
      return repo.store.put(obj as unknown as AnyObject);
    };
    const guarded = chance(governed ? 0.85 : 0.3);
    if (guarded) await repo.setProtection({
      view: "main", requiredApprovals: int(4), requireOwnerApproval: chance(0.3), requiredChecks: some<EvidenceKind>(["unit_test", "lint"], 0.3),
      finalizeRole: pick(["maintainer", "maintainer", "admin"]), requireSignedOps: chance(0.5), requireUpToDate: true, allowForcePush: chance(0.2),
      ...(chance(0.5) ? { requireBoundEvidence: true } : {}),
    });

    // createIntent 는 지금 시각을 적어서, 같은 seed 라도 작업의 oid 가 달라진다.
    const intent = await repo.store.put({ type: "intent", title: "one", owner: "human:h", kind: "feature", priority: "normal", constraints: [], successCriteria: [], allowedScopes: [], createdAt: at(0) });
    const ops: string[] = [];
    const operate = async (n: number): Promise<void> => {
      for (; n > 0; n--) {
        const path = pick(["a.ts", "b.ts", "c.ts"]);
        const deps = some(ops, 0.4);
        if (chance(0.03)) deps.push(`operation_${"0".repeat(31)}${int(10)}`); // 아직 오지 않은 작업
        const by = pick(AUTHORS);
        ops.push(await put({
          type: "operation", sessionOid: "session_1", intentOid: intent, actor: by.actor, target: { entityKind: "file", entityId: path },
          body: { kind: "put_file", path, blobOid: await repo.putBlob(`${path} ${int(4)}`) }, causalDeps: deps, declaredPurpose: `p${ops.length}`,
          ...(chance(0.15) ? { effects: { changesBehavior: true } } : {}), ...(chance(0.1) ? { workspace: "w" } : {}), lamport: ops.length + 1,
        }, by));
      }
    };
    const checkpoints: string[] = [];
    const bound = pick([0.1, 0.6]); // 증거에 트리를 적는 비율
    let previous: string | null = null;
    for (let round = 0; round < 4; round++) {
      await operate(1 + int(3));
      if (chance(0.3)) {
        const op = await put({ type: "operation", sessionOid: "session_1", intentOid: intent, actor: OUTSIDER.actor, target: { entityKind: "file", entityId: "o" }, body: { kind: "note" }, causalDeps: [], declaredPurpose: "o", lamport: 1 }, OUTSIDER);
        if (chance(0.6)) await put({ type: "promotion", ops: [op], by: PROMOTER.actor.id }, PROMOTER);
      }
      const { treeHash } = await (await Repo.open(dir)).materialize("main");
      for (let n = int(5); n > 0; n--) {
        await put({
          type: "evidence", forOps: some(ops, 0.7), kind: pick(["unit_test", "unit_test", "lint"]), result: pick(["pass", "pass", "pass", "fail"]), producedBy: CI.actor,
          ...(chance(bound) ? { treeHash: chance(0.8) ? treeHash : "another" } : {}),
        }, CI);
      }
      if (chance(0.15)) await put({ type: "override", view: "main", waiveChecks: ["unit_test"], reason: "r", by: "human:z", expiresAt: chance(0.7) ? "2999-01-01T00:00:00.000Z" : at(0) }, REVIEWERS[3]!);
      const workspace = chance(0.08) ? "w" : undefined;
      const checkpoint = await (await Repo.open(dir)).createCheckpoint("main", `c${round}`, workspace ? { workspace } : undefined);
      checkpoints.push(checkpoint);
      // 승인이 어느 head 를 바꾸는 것인지 적는다. TS 는 보지 않으므로, 적지 않은 것도 섞는다.
      const replaces = await repo.protectedHead("main");
      const unnamed: { approval: Record<string, unknown>; by: Person }[] = [];
      for (const by of some(REVIEWERS, 0.5)) {
        const approval = { type: "approval", checkpointOid: checkpoint, by: by.actor.id, verdict: chance(0.9) ? "approve" : "request_changes" };
        const names = replaces !== null && chance(0.7);
        await put(names ? { ...approval, replaces } : approval, by);
        if (!names) unnamed.push({ approval, by });
      }
      const late = chance(0.3); // 체크포인트 뒤에 온 작업
      const before = `${dir}-before`;
      if (late) {
        await cp(dir, before, { recursive: true });
        await operate(1);
      }

      // 보호 설정이 없으면 Rust 는 maintainer 이상만 받는다
      const by = chance(0.8) ? REVIEWERS[3]! : pick(guarded ? PEOPLE.filter((p) => p.role) : REVIEWERS.slice(2));
      const head = await repo.protectedHead("main");
      const parent: string | null = chance(0.85) ? head : pick([null, previous, ...checkpoints]);
      const message = `finalize:main:${checkpoint}:${parent ?? ""}`;
      const copy = `${dir}-copy`;
      await cp(dir, copy, { recursive: true });
      const ask = (dir: string): Promise<Answer> => rust<Answer>("finalize", {
        dir, view: "main", checkpoint, parent, by: by.actor.id, signature: governed ? signMessage(by.key.privateKey, message) : undefined, roots: governed ? [root.publicKey] : [],
      });
      let got = await ask(copy);
      const want: Answer = await (await Repo.open(dir)).finalize({ view: "main", newCheckpoint: checkpoint, parentHead: parent, by: by.actor.id });
      const what = `seed ${seed} · ${round} · ${JSON.stringify({ got, want })} — 다시 돌리기: AVCS_CROSS_SEED=${seed} npm run cross`;
      // head 의 작업이 빠지면 Rust 는 지금 head 를 적은 승인만 센다. 모두 적으면 답이 같다.
      if (got.code === "replaces") {
        assert.ok(head !== null && unnamed.length > 0, what);
        const copied = await Repo.open(copy);
        for (const { approval, by } of unnamed) {
          const named: Record<string, unknown> = { ...approval, replaces: head, createdAt: at(clock) };
          named.sig = { keyId: by.actor.id, alg: "ed25519", sig: signMessage(by.key.privateKey, computeOid("approval", named)) };
          await copied.store.put(named as unknown as AnyObject);
        }
        seen.replaces = (seen.replaces ?? 0) + 1;
        got = await ask(copy);
        assert.notEqual(got.code, "replaces", what);
      }
      // 결정을 기다리거나 충돌에서 진 작업이 있던 체크포인트는, 그 뒤에 작업이 더 오면 Rust 가 다시 만들라고 한다.
      if (got.code === "tree" && late) {
        // 까닭이 그것뿐인지: 뒤에 온 작업이 없으면 답이 같고, 이력 밖에 접기에 드는 작업이 있었다.
        const then = await ask(before);
        assert.equal(then.finalized, want.finalized, `${what} · 뒤에 온 작업이 없을 때 ${JSON.stringify(then)}`);
        assert.notEqual(then.code, "tree", what);
        const old = await Repo.open(before);
        const history = await historyOf(old, checkpoint);
        const outside = [...(await old.materialize("main")).statuses].filter(([oid]) => !history.has(oid)).map(([, status]) => status);
        const folded = outside.filter((s) => s !== "quarantined");
        assert.ok(folded.length > 0 && !folded.includes("accepted"), `${what} · 이력 밖의 작업 ${JSON.stringify(outside)}`);
        const cause = `${folded.includes("needs_decision") ? "결정을 기다림" : [...new Set(folded)].sort().join("+")} · TS 는 ${want.finalized ? "통과" : "거절"}`;
        causes[cause] = (causes[cause] ?? 0) + 1;
        seen.tree = (seen.tree ?? 0) + 1;
        for (const d of [copy, before]) await rm(d, { recursive: true, force: true });
        break;
      }
      // 지금 head 에 든 작업 가운데 지금 뷰로 만든 체크포인트에도 들 것이 빠지면 Rust 는 거절한다.
      if (got.code === "rollback") {
        const now = await Repo.open(copy);
        const history = await historyOf(now, checkpoint);
        const kept = await historyOf(now, await now.createCheckpoint("main", "now"));
        const lost = [...(await historyOf(now, head!))].filter((oid) => !history.has(oid));
        assert.ok(lost.some((oid) => kept.has(oid)), `${what} · 빠지는 작업 ${JSON.stringify(lost)}`);
        seen.rollback = (seen.rollback ?? 0) + 1;
        for (const d of [copy, before]) await rm(d, { recursive: true, force: true });
        break;
      }
      assert.equal(got.finalized, want.finalized, what);
      assert.equal(got.code === "head_moved", /^head moved/.test(want.reason ?? ""), what);
      assert.equal(await (await Repo.open(copy)).protectedHead("main"), await repo.protectedHead("main"), what);
      for (const d of [copy, before]) await rm(d, { recursive: true, force: true });
      const code = got.code ?? "finalized";
      seen[code] = (seen[code] ?? 0) + 1;
      if (got.finalized) previous = head;
    }
    await rm(dir, { recursive: true, force: true });
  };
  for (let i = 0; i < SEEDS.length; i += 8) await Promise.all(SEEDS.slice(i, i + 8).map(check));
  console.log(`# ${JSON.stringify(seen)} · tree 의 까닭 ${JSON.stringify(causes)}`);
  if (ONE === undefined)
    for (const what of ["finalized", "head_moved", "role", "check", "unbound", "approvals"])
      assert.ok((seen[what] ?? 0) >= SEEDS.length / 40, `「${what}」 이 거의 나오지 않았다: ${JSON.stringify(seen)}`);
});
