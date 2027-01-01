// TS ↔ Rust integrate 차분 시험 — 같은 저장소에 같은 요청을 하면 답과 남기는 기록이 같아야 한다.
//
// 저장소를 TS 로 만들고, 요청마다 그 사본에 Rust 로 먼저 물은 뒤 원본에 TS 로 묻는다.
// Rust 가 일부러 더 엄하게 보는 것은 crates/README.md 에 적었고 여기서는 되도록 만들지 않는다.
//
//   AVCS_CROSS_SEED=<seed> npm run cross        그 seed 만
//   AVCS_CROSS_RUNS=<n>    npm run cross        묶음마다 n 개 (여기서는 그 1/20)
import { after, test } from "node:test";
import assert from "node:assert/strict";
import { createHash, randomInt } from "node:crypto";
import { cp, mkdtemp, rename, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { computeOid } from "../../reference/src/core/canonical.ts";
import { generateKeypair, signMessage } from "../../reference/src/core/identity.ts";
import { Repo } from "../../reference/src/api/repo.ts";
import { MATERIALIZER_VERSION, defaultPolicy } from "../../reference/src/reducer/policy.ts";
import type { Actor, AnyObject, Checkpoint, Evidence, EvidenceKind, Integration, RoleName } from "../../reference/src/objects/types.ts";
import { mulberry32, rust } from "./_xcheck.ts";

const ONE = process.env.AVCS_CROSS_SEED;
const RUNS = Math.ceil(Number(process.env.AVCS_CROSS_RUNS ?? 400) / 20);
const SEEDS = ONE !== undefined ? [Number(ONE)] : [1124522669, ...Array(RUNS).keys(), ...Array.from({ length: RUNS }, () => randomInt(2 ** 32))];

const scratch = await mkdtemp(join(tmpdir(), "avcs-cross-integrate-"));
after(() => rm(scratch, { recursive: true, force: true }));

const root = { keyId: "root", ...generateKeypair() };
type Person = { actor: Actor; role: RoleName; key: { publicKey: string; privateKey: string } };
const person = (kind: Actor["kind"], id: string, role: RoleName): Person => ({ actor: { kind, id }, role, key: generateKeypair() });
const AUTHORS = [person("ai_agent", "ai:a", "proposer"), person("human", "human:b", "proposer")];
const CI = person("ci_bot", "ci:x", "proposer");
const REVIEWERS = [person("human", "human:r", "reviewer"), person("human", "human:s", "reviewer"), person("human", "human:m", "maintainer"), person("human", "human:z", "admin")];
const PEOPLE = [...AUTHORS, CI, ...REVIEWERS];
const at = (n: number): string => new Date(Date.UTC(2026, 0, 1) + n * 1000).toISOString();

type Answer = Record<string, unknown> & { verdict: string; code?: string; reason?: string };
/** TS 에는 없는 까닭. 여기에 들지 않는 거절은 TS 도 거절해야 한다. */
const STRICTER = new Set(["replaces", "rollback", "tree", "tree_as_head", "unaccepted"]);

/** 시각과 oid 는 부를 때마다 다르므로 빼고, 남긴 것을 모두 견준다. */
const traces = async (dir: string, answer: Answer, ticketId: string): Promise<unknown> => {
  const repo = await Repo.open(dir);
  const shape = async (oid: unknown): Promise<unknown> => {
    if (typeof oid !== "string" || !oid) return null;
    const { oid: _, createdAt, ...rest } = await repo.store.get<Checkpoint>(oid);
    return rest;
  };
  const ref = await repo.store.getRef(`integration:main:${ticketId}`);
  const record = ref ? await repo.store.get<Integration>(ref) : null;
  const raw = await repo.store.readAux(join("queue", "main.json"));
  const held = raw ? (JSON.parse(raw.toString("utf8")) as Record<string, unknown> | null) : null;
  return {
    head: await shape(await repo.protectedHead("main")),
    integrated: await shape(answer.integratedCheckpoint),
    record: record && { ...record, oid: 0, createdAt: 0, reason: 0, baseHead: 0, conflictKeys: record.conflictKeys?.toSorted(), carriedApprovals: record.carriedApprovals?.toSorted(), resultCheckpoint: await shape(record.resultCheckpoint) },
    held: held && { ...held, expiresAt: 0, integratedCheckpoint: await shape(held.integratedCheckpoint) },
  };
};
const plain = ({ verdict, packet, treeHash, requiredChecks, missingLocally, ticketId, behindTicket }: Answer): unknown => ({
  verdict, treeHash, requiredChecks, ticketId, behindTicket,
  missingLocally: Array.isArray(missingLocally) ? [...new Set(missingLocally)].sort() : undefined,
  packet: JSON.parse(JSON.stringify(packet ?? null)),
});

/**
 * 기다리던 트리의 증거 가운데, 합친 이력에서 `accepted` 인 작업에 대한 것이 아닌 것. TS 는 트리만 보고 이것도 세지만
 * Rust 는 세지 않는다(crates/README.md). Rust 의 답을 보지 않고, 저장된 것과 TS 의 접기로만 고른다.
 */
const outside = async (dir: string, checkpoint: string, ticketId: string): Promise<string[]> => {
  const repo = await Repo.open(dir);
  const raw = await repo.store.readAux(join("queue", "main.json"));
  const held = raw ? (JSON.parse(raw.toString("utf8")) as { ticketId: string; treeHash: string } | null) : null;
  if (held?.ticketId !== ticketId) return []; // TS 는 기다리던 요청에만 트리의 증거를 본다
  const heads: string[] = [];
  for (const oid of [await repo.protectedHead("main"), checkpoint]) if (oid) heads.push(...(await repo.store.get<Checkpoint>(oid)).headOps);
  const { treeHash, statuses, conflicts } = await repo.materializeAt([...new Set(heads)]);
  if (conflicts.length || held.treeHash !== treeHash) return [];
  const all = await repo.store.collect<Evidence>("evidence");
  return all.filter((e) => e.treeHash === treeHash && !e.forOps.some((o) => statuses.get(o) === "accepted")).map((e) => e.oid!);
};

test("같은 요청에 같은 답을 하고 같은 기록을 남긴다", async () => {
  const seen: Record<string, number> = {};
  const count = (what: string): void => void (seen[what] = (seen[what] ?? 0) + 1);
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
      for (const p of PEOPLE) await repo.registerMembership({ actorId: p.actor.id, publicKey: p.key.publicKey, role: p.role, actorKind: p.actor.kind, root });
      await repo.setPolicy({ ...defaultPolicy(), requireSignedEvidence: true, requireSignedDecisions: true });
    }
    let clock = 0;
    const put = async (obj: Record<string, unknown>, by: Person): Promise<string> => {
      obj = { ...obj, createdAt: at(clock++) };
      if (governed) obj = { ...obj, sig: { keyId: by.actor.id, alg: "ed25519", sig: signMessage(by.key.privateKey, computeOid(obj.type as string, obj)) } };
      return repo.store.put(obj as unknown as AnyObject);
    };
    const guarded = governed && chance(0.85);
    const modes = [undefined, "carry-disjoint", "carry-always", "fresh"] as const;
    if (guarded) {
      const evidenceMode = pick(modes);
      await repo.setProtection({
        view: "main", requiredApprovals: chance(0.7) ? 0 : 1 + int(2), requireOwnerApproval: chance(0.15), requiredChecks: some<EvidenceKind>(["unit_test", "lint"], 0.5),
        finalizeRole: pick(["maintainer", "maintainer", "admin"]), requireSignedOps: false, requireUpToDate: true, allowForcePush: false,
        ...(chance(0.2) ? { requireBoundEvidence: true } : {}),
        ...(evidenceMode ? { integration: { evidenceMode, ...(chance(0.3) ? { carryApprovals: chance(0.5) } : {}), ...(chance(0.2) ? { reserveTtlMs: 0 } : {}) } } : {}),
      });
    }
    const intent = await repo.store.put({ type: "intent", title: "one", owner: "human:h", kind: "feature", priority: "normal", constraints: [], successCriteria: [], allowedScopes: [], createdAt: at(0) });
    const ops: string[] = [];
    const operate = async (deps: string[]): Promise<string> => {
      const path = pick(["a.ts", "b.ts", "c.ts", "d.ts", "e.ts"]);
      const by = pick(AUTHORS);
      if (chance(0.03)) deps = [...deps, `operation_${"0".repeat(31)}${int(10)}`]; // 아직 오지 않은 작업
      const op = await put({
        type: "operation", sessionOid: "session_1", intentOid: intent, actor: by.actor, target: { entityKind: "file", entityId: path },
        body: { kind: "put_file", path, blobOid: await repo.putBlob(`${path} ${int(4)}`) }, causalDeps: deps, declaredPurpose: `p${ops.length}`, lamport: ops.length + 1,
      }, by);
      ops.push(op);
      return op;
    };
    const pass = (forOps: string[], kind: EvidenceKind, treeHash: string | undefined, result = "pass"): Promise<string> =>
      put({ type: "evidence", forOps, kind, result, producedBy: CI.actor, ...(treeHash ? { treeHash } : {}) }, CI);
    /** `heads` 까지의 체크포인트. 증거는 createCheckpoint 처럼 모은다. */
    const freeze = async (heads: string[], summary: string): Promise<string> => {
      const now = await Repo.open(dir);
      let result = await now.materializeAt(heads);
      for (const kind of ["unit_test", "lint"] as const) if (chance(0.9)) await pass(heads, kind, chance(0.4) ? result.treeHash : undefined, chance(0.9) ? "pass" : "fail");
      result = await (await Repo.open(dir)).materializeAt(heads);
      const [evidence, evidenceBinding]: [Checkpoint["evidence"], NonNullable<Checkpoint["evidenceBinding"]>] = [{}, {}];
      for (const e of (await repo.store.collect<Evidence>("evidence")).sort((a, b) => (a.createdAt < b.createdAt ? -1 : 1))) {
        if (!e.forOps.some((o) => result.statuses.get(o) === "accepted") || (e.treeHash && e.treeHash !== result.treeHash)) continue;
        const binding = e.treeHash ? "bound" : "legacy";
        if (evidenceBinding[e.kind] === "bound" && binding === "legacy") continue;
        [evidence[e.kind], evidenceBinding[e.kind]] = [e.result, binding];
      }
      return repo.store.put({
        type: "checkpoint", viewOid: (await repo.store.getRef("view:main"))!, headOps: result.headOps.length ? result.headOps : heads, treeHash: result.treeHash, policyOid: (await repo.store.getRef("policy"))!,
        materializerVersion: MATERIALIZER_VERSION, evidence, ...(Object.keys(evidenceBinding).length ? { evidenceBinding } : {}), status: "draft", summary, createdAt: at(clock++),
      });
    };

    const asked: { checkpoint: string; ticketId?: string; heads: string[] }[] = [];
    let waiting: (typeof asked)[number] | undefined; // 증거를 기다리는 요청
    for (let round = 0; round < 8; round++) {
      let request = waiting && chance(0.6) ? waiting : asked.length > 0 && chance(0.2) ? pick(asked) : undefined;
      if (!request) {
        // 지금 head 위에, 그 옆에, 또는 아무것도 없는 곳에 쌓는다.
        const now = await repo.protectedHead("main");
        const base = now ? (await repo.store.get<Checkpoint>(now)).headOps : [];
        let heads = chance(0.2) ? base : some(ops, 0.2);
        for (let n = 1 + int(2); n > 0; n--) heads = [await operate(heads)];
        const checkpoint = await freeze(heads, `c${round}`);
        for (const by of some(REVIEWERS, 0.6)) {
          await put({ type: "approval", checkpointOid: checkpoint, by: by.actor.id, verdict: chance(0.95) ? "approve" : "request_changes", ...(now ? { replaces: now } : {}) }, by);
        }
        request = { checkpoint, heads, ...(chance(0.3) ? { ticketId: `t${round}` } : {}) };
        asked.push(request);
      }
      const { checkpoint, ticketId } = request;
      const by = guarded ? (chance(0.85) ? REVIEWERS[3]! : pick(PEOPLE)) : pick(REVIEWERS.slice(2));
      const dryRun = chance(0.15);
      const message = `integrate:main:${checkpoint}:${ticketId ?? ""}`;
      const copy = `${dir}-copy`;
      await cp(dir, copy, { recursive: true });
      const what = (more: unknown): string => `seed ${seed} · ${round} · ${JSON.stringify(more)} — 다시 돌리기: AVCS_CROSS_SEED=${seed} npm run cross`;
      const got = await rust<Answer>("integrate", {
        dir: copy, view: "main", checkpoint, by: by.actor.id, ticketId, dryRun, signature: governed ? signMessage(by.key.privateKey, message) : undefined, roots: governed ? [root.publicKey] : [],
      });
      const ticket = ticketId ?? createHash("sha256").update(`main:${checkpoint}`).digest("hex");
      // 세지 않을 증거가 있으면 그것을 뺀 사본에 묻는다. 그 사본에 뺀 것을 도로 넣어 다음 차례를 잇는다.
      const without = await outside(dir, checkpoint, ticket);
      const asks = without.length ? `${dir}-without` : dir;
      if (without.length) {
        count("증거를 뺌");
        await cp(dir, asks, { recursive: true });
        const { store } = await Repo.open(asks);
        for (const oid of without) await store.deleteObject(oid);
      }
      const want = (await (await Repo.open(asks)).submitIntegration({ view: "main", checkpoint, by: by.actor.id, ...(ticketId ? { ticketId } : {}), dryRun })) as Answer;
      if (without.length) {
        await cp(join(dir, ".avcs", "objects"), join(asks, ".avcs", "objects"), { recursive: true, force: false });
        await rm(dir, { recursive: true, force: true });
        await rename(asks, dir);
      }
      const code = got.code ?? got.verdict;
      count(dryRun ? `dry:${code}` : code);
      if (got.verdict !== want.verdict && STRICTER.has(got.code ?? "")) {
        count(`더 엄함:${got.code} · TS 는 ${want.verdict}`);
        await rm(copy, { recursive: true, force: true });
        break;
      }
      assert.deepEqual(plain(got), plain(want), what({ got, want }));
      assert.deepEqual(await traces(copy, got, ticket), await traces(dir, want, ticket), what({ got, want }));
      if (got.verdict === "advanced" && !dryRun) {
        const { evidenceBinding, resultCheckpoint } = await repo.store.get<Integration>(want.integration as string);
        count(`${resultCheckpoint ? "합침" : "그대로"}:${evidenceBinding}`);
      }
      if (request === waiting) waiting = undefined;
      if (want.verdict === "needs_evidence" && !dryRun) waiting = request;
      if (waiting === request && chance(0.8))
        for (const kind of want.requiredChecks as EvidenceKind[]) await pass(ops, kind, want.treeHash as string);
      await rm(copy, { recursive: true, force: true });
    }
    await rm(dir, { recursive: true, force: true });
  };
  for (let i = 0; i < SEEDS.length; i += 8) await Promise.all(SEEDS.slice(i, i + 8).map(check));
  console.log(`# ${JSON.stringify(seen)}`);
  if (ONE === undefined)
    for (const what of ["advanced", "conflict", "needs_evidence", "role", "missing", "check", "합침:carried", "합침:fresh", "그대로:fresh"])
      assert.ok((seen[what] ?? 0) >= SEEDS.length / 40, `「${what}」 이 거의 나오지 않았다: ${JSON.stringify(seen)}`);
});
