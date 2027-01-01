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
import { computeOid } from "../../reference/src/core/canonical.ts";
import { generateKeypair, signMessage } from "../../reference/src/core/identity.ts";
import { Repo } from "../../reference/src/api/repo.ts";
import { defaultPolicy } from "../../reference/src/reducer/policy.ts";
import type { Actor, AnyObject, Checkpoint, EvidenceKind, Operation, RoleName } from "../../reference/src/objects/types.ts";
import { mulberry32, rust } from "./_xcheck.ts";

const ONE = process.env.AVCS_CROSS_SEED;
const RUNS = Math.ceil(Number(process.env.AVCS_CROSS_RUNS ?? 400) / 10);
// 2355452959: 거절된 작업이 체크포인트에 든 작업 위에 있어 `sameWithoutRejected` 까지 가는 seed
// 1665327263, 799049441: 뒤에 온 작업이 없으면 `replaces` 라고 하는 seed
// 1063372020: `rollback` 이고, 지금 뷰로 만든 체크포인트의 이력이 아직 오지 않은 작업을 가리키는 seed
const SEEDS = ONE !== undefined ? [Number(ONE)] : [2355452959, 1665327263, 799049441, 1063372020, ...Array(RUNS).keys(), ...Array.from({ length: RUNS }, () => randomInt(2 ** 32))];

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

/** 아직 오지 않은 작업의 oid. 저장소에 없는 작업은 이것뿐이다. */
const NOT_YET = Array.from({ length: 10 }, (_, n) => `operation_${"0".repeat(31)}${n}`);

/** 체크포인트에서 거슬러 올라간 모든 작업. 아직 오지 않은 작업은 세지 않고, 그 밖의 작업을 읽지 못하면 던진다. */
const historyOf = async (repo: Repo, checkpoint: string): Promise<Set<string>> => {
  const history = new Set<string>();
  for (const todo = [...(await repo.store.get<Checkpoint>(checkpoint)).headOps]; todo.length; ) {
    const oid = todo.pop()!;
    if (history.has(oid) || NOT_YET.includes(oid)) continue;
    history.add(oid);
    todo.push(...(await repo.store.get<Operation>(oid)).causalDeps);
  }
  return history;
};

type Answer = { finalized: boolean; code?: string; reason?: string };
type Approval = { approval: Record<string, unknown>; by: Person };

const signed = (obj: Record<string, unknown>, by: Person): Record<string, unknown> =>
  ({ ...obj, sig: { keyId: by.actor.id, alg: "ed25519", sig: signMessage(by.key.privateKey, computeOid(obj.type as string, obj)) } });

/** Rust 에게 묻는다. */
const askRust = (dir: string, checkpoint: string, parent: string | null, by: Person, governed: boolean): Promise<Answer> => rust<Answer>("finalize", {
  dir, view: "main", checkpoint, parent, by: by.actor.id, roots: governed ? [root.publicKey] : [],
  signature: governed ? signMessage(by.key.privateKey, `finalize:main:${checkpoint}:${parent ?? ""}`) : undefined,
});

/** 체크포인트에 든 작업 위에 만들었지만 거절되어 체크포인트에 들지 않은 작업. */
const rejectedOutside = async (repo: Repo, checkpoint: string): Promise<string[]> => {
  const history = await historyOf(repo, checkpoint);
  const found: string[] = [];
  for (const [oid, status] of (await repo.materialize("main")).statuses) {
    if (status !== "rejected" || history.has(oid)) continue;
    if ((await repo.store.get<Operation>(oid)).causalDeps.some((dep) => history.has(dep))) found.push(oid);
  }
  return found;
};

/**
 * `dir` 의 사본에서 `rejectedOutside` 를 빼고 TS 에게 다시 묻는다. 뺄 것이 없거나, 빼면 체크포인트의 내용이 달라지면 null.
 * TS 는 검사 결과를 체크포인트를 만들 때 적으므로 체크포인트를 다시 만들고, 승인도 거기에 옮긴다.
 */
const askWithoutRejected = async (dir: string, checkpoint: string, parent: string | null, by: Person, approvals: Approval[], governed: boolean): Promise<Answer | null> => {
  const copy = `${dir}-without`;
  await cp(dir, copy, { recursive: true });
  try {
    const full = await Repo.open(copy);
    const rejected = await rejectedOutside(full, checkpoint);
    if (rejected.length === 0) return null;
    const was = await full.store.get<Checkpoint>(checkpoint);
    for (const oid of rejected) await full.store.deleteObject(oid);
    const repo = await Repo.open(copy);
    const again = await repo.createCheckpoint("main", "again");
    const now = await repo.store.get<Checkpoint>(again);
    if (now.treeHash !== was.treeHash || [...now.headOps].sort().join() !== [...was.headOps].sort().join()) return null;
    for (const { approval, by } of approvals) {
      const moved = { ...approval, checkpointOid: again };
      await repo.store.put((governed ? signed(moved, by) : moved) as unknown as AnyObject);
    }
    return await repo.finalize({ view: "main", newCheckpoint: again, parentHead: parent, by: by.actor.id });
  } finally {
    await rm(copy, { recursive: true, force: true });
  }
};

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
      if (governed) obj = signed(obj, by);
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
        if (chance(0.03)) deps.push(NOT_YET[int(10)]!);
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
      const unnamed: Approval[] = [];
      const approvals: Approval[] = [];
      for (const by of some(REVIEWERS, 0.5)) {
        const approval: Record<string, unknown> = { type: "approval", checkpointOid: checkpoint, by: by.actor.id, verdict: chance(0.9) ? "approve" : "request_changes" };
        const names = replaces !== null && chance(0.7);
        approvals.push({ approval: { ...approval, createdAt: at(clock) }, by });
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
      const copy = `${dir}-copy`;
      await cp(dir, copy, { recursive: true });
      const ask = (dir: string): Promise<Answer> => askRust(dir, checkpoint, parent, by, governed);
      let got = await ask(copy);
      const want: Answer = await (await Repo.open(dir)).finalize({ view: "main", newCheckpoint: checkpoint, parentHead: parent, by: by.actor.id });
      const what = `seed ${seed} · ${round} · ${JSON.stringify({ got, want })} — 다시 돌리기: AVCS_CROSS_SEED=${seed} npm run cross`;
      // head 의 작업이 빠지면 Rust 는 지금 head 를 적은 승인만 센다. 모두 적으면 답이 같다.
      const nameHead = async (dir: string, answer: Answer): Promise<Answer> => {
        if (answer.code !== "replaces") return answer;
        assert.ok(head !== null && unnamed.length > 0, what);
        const repo = await Repo.open(dir);
        for (const { approval, by } of unnamed) {
          const named = signed({ ...approval, replaces: head, createdAt: at(clock) }, by);
          await repo.store.put(named as unknown as AnyObject);
        }
        seen.replaces = (seen.replaces ?? 0) + 1;
        const again = await ask(dir);
        assert.notEqual(again.code, "replaces", what);
        return again;
      };
      got = await nameHead(copy, got);
      // Rust 는 체크포인트에 든 작업만 보고 검사를 센다. 그 위에 만든 작업이 거절되었으면 TS 와 다를 수 있다.
      // 그런 작업이 없는 저장소의 TS 와 답이 같을 때만 넘긴다. `from` 은 아직 확정하지 않은 저장소다.
      const sameWithoutRejected = async (answer: Answer, from: string): Promise<boolean> => {
        const ofChecks = answer.finalized ? /^required check /.test(want.reason ?? "") : ["check", "unbound"].includes(answer.code ?? "");
        if (!ofChecks) return false;
        const without = await askWithoutRejected(from, checkpoint, parent, by, approvals, governed);
        if (without?.finalized !== answer.finalized) return false;
        seen["거절된 작업을 빼면 같음"] = (seen["거절된 작업을 빼면 같음"] ?? 0) + 1;
        return true;
      };
      // 결정을 기다리거나 충돌에서 진 작업이 있던 체크포인트는, 그 뒤에 작업이 더 오면 Rust 가 다시 만들라고 한다.
      if (got.code === "tree" && late) {
        // 까닭이 그것뿐인지: 뒤에 온 작업이 없으면 답이 같고, 이력 밖에 접기에 드는 작업이 있었다.
        const asked = `${before}-asked`;
        await cp(before, asked, { recursive: true });
        const then = await nameHead(asked, await ask(asked));
        await rm(asked, { recursive: true, force: true });
        if (then.finalized !== want.finalized && !(await sameWithoutRejected(then, before))) assert.equal(then.finalized, want.finalized, `${what} · 뒤에 온 작업이 없을 때 ${JSON.stringify(then)}`);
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
      // 거절한 쪽의 저장소는 head 가 그대로다. 두 저장소의 head 가 달라졌으니 이 seed 는 여기까지 본다.
      if (got.finalized !== want.finalized && (await sameWithoutRejected(got, late ? before : got.finalized ? dir : copy))) {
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

// 같은 파일을 같은 내용으로 올린 두 작업이 체크포인트에 들었고, 그중 하나(`covered`) 위에 만든 작업은 거절되어 들지 않았다.
// `covered` 는 그 위에 다른 파일을 고친 작업이 있어 체크포인트에 든다.
for (const { name, reports, finalized } of [
  { name: "그 작업의 통과를 센다", reports: [["covered", "pass"]], finalized: true },
  { name: "그 작업의 실패를 센다", reports: [["other", "pass"], ["covered", "fail"]], finalized: false },
] as const)
  test(`체크포인트에 든 작업 위의 작업이 거절되어도 ${name}`, async () => {
    const dir = await mkdtemp(join(scratch, "fixed-"));
    const repo = await Repo.init(dir);
    const [author, maintainer] = [AUTHORS[0]!, REVIEWERS[2]!];
    for (const p of [author, CI, maintainer]) await repo.registerMembership({ actorId: p.actor.id, publicKey: p.key.publicKey, role: p.role!, actorKind: p.actor.kind, root });
    await repo.setPolicy({ ...defaultPolicy(), requireSignedEvidence: true, requireSignedDecisions: true });
    await repo.setProtection({
      view: "main", requiredApprovals: 0, requireOwnerApproval: false, requiredChecks: ["unit_test"], finalizeRole: "maintainer",
      requireSignedOps: true, requireUpToDate: true, allowForcePush: false,
    });
    let clock = 0;
    const put = (obj: Record<string, unknown>, by: Person): Promise<string> => repo.store.put(signed({ ...obj, createdAt: at(clock++) }, by) as unknown as AnyObject);
    const intentOid = await repo.store.put({ type: "intent", title: "one", owner: "human:h", kind: "feature", priority: "normal", constraints: [], successCriteria: [], allowedScopes: [], createdAt: at(0) });
    const edit = async (path: string, text: string, causalDeps: string[], lamport: number): Promise<string> => put({
      type: "operation", sessionOid: "session_1", intentOid, actor: author.actor, target: { entityKind: "file", entityId: path },
      body: { kind: "put_file", path, blobOid: await repo.putBlob(text) }, causalDeps, declaredPurpose: `p${lamport}`, lamport,
    }, author);
    const ops = { other: await edit("a.ts", "same", [], 1), covered: await edit("a.ts", "same", [], 2) };
    await edit("b.ts", "next", [ops.covered], 3);
    const above = await edit("a.ts", "new", [ops.covered], 4);
    await put({ type: "decision", conflictId: "c", chosenOps: [], rejectedOps: [above], reason: "r", decidedBy: maintainer.actor }, maintainer);
    for (const [op, result] of reports) await put({ type: "evidence", forOps: [ops[op]], kind: "unit_test", result, producedBy: CI.actor }, CI);

    const checkpoint = await (await Repo.open(dir)).createCheckpoint("main", "c");
    const history = await historyOf(repo, checkpoint);
    assert.ok(history.has(ops.other) && history.has(ops.covered), "두 작업이 체크포인트에 든다");
    assert.deepEqual(await rejectedOutside(await Repo.open(dir), checkpoint), [above]);

    const without = await askWithoutRejected(dir, checkpoint, null, maintainer, [], true);
    assert.equal(without?.finalized, finalized, `거절된 작업이 없을 때의 TS ${JSON.stringify(without)}`);
    const got = await askRust(dir, checkpoint, null, maintainer, true);
    assert.equal(got.finalized, finalized, `Rust ${JSON.stringify(got)}`);
    if (!finalized) assert.equal(got.code, "check");
  });
