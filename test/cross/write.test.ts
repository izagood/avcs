// TS ↔ Rust 쓰기 차분 시험 — 같은 때에 같은 것을 쓰면 오브젝트·oid·서명·로그·색인·ref 가 모두 같아야 한다.
//
// 저장소 셋에 같은 일을 한다. 하나는 TS 만, 하나는 Rust 만, 하나는 둘이 번갈아 쓴다.
//
//   AVCS_CROSS_SEED=<seed> npm run cross        그 seed 만
//   AVCS_CROSS_RUNS=<n>    npm run cross        묶음마다 n 개 (여기서는 그 1/20)
import { after, mock, test } from "node:test";
import assert from "node:assert/strict";
import { randomInt } from "node:crypto";
import { cp, mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { generateKeypair, signMessage } from "../../reference/src/core/identity.ts";
import { Repo } from "../../reference/src/api/repo.ts";
import { defaultPolicy } from "../../reference/src/reducer/policy.ts";
import type { Actor, OperationBody, RoleName, ScopeRef } from "../../reference/src/objects/types.ts";
import { mulberry32, rust } from "./_xcheck.ts";

type Json = Record<string, unknown>;
type Key = { keyId: string; privateKey: string };

const ONE = process.env.AVCS_CROSS_SEED;
const RUNS = Math.ceil(Number(process.env.AVCS_CROSS_RUNS ?? 400) / 20);
const SEEDS = ONE !== undefined ? [Number(ONE)] : [...Array(RUNS).keys(), ...Array.from({ length: RUNS }, () => randomInt(2 ** 32))];

const scratch = await mkdtemp(join(tmpdir(), "avcs-cross-write-"));
after(() => rm(scratch, { recursive: true, force: true }));

const plain = (x: unknown): unknown => JSON.parse(JSON.stringify(x));
const root = { keyId: "root", ...generateKeypair() };
const person = (kind: Actor["kind"], id: string, role: RoleName, more: Partial<Actor> = {}) => ({ actor: { kind, id, ...more } as Actor, role, key: generateKeypair() });
const PEOPLE = [
  person("ai_agent", "ai:a", "proposer", { model: "m-1" }),
  person("ai_agent", "ai:b", "proposer"),
  person("human", "human:h", "maintainer", { name: "하나", email: "h@example.invalid" }),
  person("human", "human:k", "reviewer"),
  person("ci_bot", "ci:x", "proposer"),
];

test("같은 때에 같은 것을 쓰면 저장소가 같다", async () => {
  mock.timers.enable({ apis: ["Date"] });
  after(() => mock.timers.reset());
  for (const seed of SEEDS) await run(seed);
});

/** 멤버가 없는 저장소와 거기에 쓰는 길. */
async function open(name: string) {
  const dir = join(scratch, name), repo = await Repo.init(dir);
  const [h, k, ci] = [PEOPLE[2]!.actor, PEOPLE[3]!.actor, PEOPLE[4]!.actor];
  const intentOid = await repo.createIntent({ title: "t", owner: h.id, kind: "feature", priority: "normal", constraints: [], successCriteria: [], allowedScopes: [] });
  const put = async (actor: Actor, text: string, causalDeps: string[] = []): Promise<string> => repo.proposeOperation({
    sessionOid: await repo.startSession({ intentOid, actor, summary: "" }), intentOid, actor, target: { entityKind: "file", entityId: "a.ts" },
    body: { kind: "put_file", path: "a.ts", blobOid: await repo.putBlob(Buffer.from(text)) }, declaredPurpose: "", causalDeps,
  });
  return { dir, repo, h, k, ci, put };
}

test("자기 작업에 스스로 낸 pass 는 Rust 에서만 신뢰도에 들지 않는다", async () => {
  for (const own of [true, false]) {
    const { dir, repo, h, k, ci, put } = await open(`own-${own}`);
    const first = await put(h, "1");
    const [one, two] = [await put(h, "2", [first]), await put(k, "3", [first])];
    await repo.attachEvidence({ forOps: [two], kind: "lint", result: "pass", producedBy: own ? k : ci });
    const ts = Object.fromEntries((await repo.materialize("main")).statuses);
    const { result } = await rust<{ result: { statuses: Json; conflicts: unknown[] } }>("view", { dir, roots: [], view: "main" });
    assert.deepEqual([ts[one], ts[two]], ["rejected", "accepted"]);
    if (own) {
      assert.deepEqual([result.statuses[one], result.statuses[two], result.conflicts.length], ["needs_decision", "needs_decision", 1]);
    } else assert.deepEqual(result.statuses, ts);
    const written = await rust<string>("write", { dir, roots: [], at: Date.now(), what: "checkpoint", object: { view: "main", summary: "s" } });
    const status = async (oid: string): Promise<unknown> => ((await repo.store.get(oid)) as unknown as Json).status;
    assert.deepEqual([await status(await repo.createCheckpoint("main", "s")), await status(written)], ["verified", own ? "draft" : "verified"]);
  }
});

test("같은 결정을 다시 서명해 쓰면 Rust 에서는 서명 있는 것이 남는다", async () => {
  const { dir, repo, h, put } = await open("signed");
  const signer = { keyId: h.id, privateKey: PEOPLE[2]!.key.privateKey };
  const op = await put(h, "1");
  const at = Date.UTC(2026, 0, 1);
  const decide = (reason: string, key?: Key): Promise<string> => rust("write", {
    dir, roots: [], at, what: "decision", signer: key,
    object: { conflictId: "c", chosenOps: [op], rejectedOps: [], reason, decidedBy: h, createdAt: "" },
  });
  const signed = async (oid: string): Promise<boolean> => ((await (await Repo.open(dir)).store.get(oid)) as unknown as Json).sig !== undefined;
  for (const keys of [[undefined, signer], [signer, undefined]]) {
    const name = `r${keys.indexOf(signer)}`;
    const oid = await decide(name, keys[0]);
    assert.equal(await signed(oid), keys[0] !== undefined);
    assert.equal(await decide(name, keys[1]), oid);
    assert.equal(await signed(oid), true);
  }
  // TS 는 먼저 쓴 것을 남긴다.
  const object = { type: "decision", conflictId: "c", chosenOps: [op], rejectedOps: [], reason: "ts", decidedBy: h, createdAt: "t" };
  const oid = await repo.store.put(object as never);
  await repo.store.put({ ...object, sig: { keyId: h.id, alg: "ed25519", sig: signMessage(signer.privateKey, oid) } } as never);
  assert.equal(await signed(oid), false);
});

async function run(seed: number): Promise<void> {
  const float = mulberry32(seed);
  const int = (n: number): number => Math.floor(float() * n);
  const chance = (p: number): boolean => float() < p;
  const pick = <T,>(xs: readonly T[]): T => xs[int(xs.length)]!;
  const some = <T,>(xs: readonly T[], p: number): T[] => xs.filter(() => chance(p));
  const maybe = <T,>(p: number, x: T): T | undefined => (chance(p) ? x : undefined);

  let now = Date.UTC(2026, int(12), 1 + int(28), int(24), int(60), int(60), int(1000));
  mock.timers.setTime(now);
  const dirs = ["ts", "rust", "both"].map((d) => join(scratch, `${seed}-${d}`));
  const first = await Repo.init(dirs[0]!);
  const governed = chance(0.7);
  if (governed) {
    for (const p of PEOPLE) await first.registerMembership({ actorId: p.actor.id, publicKey: p.key.publicKey, role: p.role, actorKind: p.actor.kind, root });
    await first.setPolicy({ ...defaultPolicy(), requireSignedEvidence: true, requireSignedDecisions: true });
  }
  for (const d of dirs.slice(1)) await cp(dirs[0]!, d, { recursive: true });
  const roots = governed ? [root.publicKey] : [];
  const repos = await Promise.all(dirs.map((d) => Repo.open(d)));
  const say = (step: number, what: string): string => `seed ${seed}, step ${step}: ${what}`;

  /** 셋에 같은 것을 쓰고, 답이 같은지 본다. */
  let step = 0;
  const all = async <T,>(what: string, ts: (repo: Repo) => Promise<T>, object: Json, signer?: Key, ttl?: number): Promise<T> => {
    step++;
    now += int(3) * 7;
    mock.timers.setTime(now);
    const rs = (dir: string): Promise<T> => rust<T>("write", { dir, roots, at: now, what, object, signer, ttl });
    const a = await ts(repos[0]!);
    assert.deepEqual(await rs(dirs[1]!), plain(a), say(step, what));
    assert.deepEqual(plain(await (chance(0.5) ? ts(repos[2]!) : rs(dirs[2]!))), plain(a), say(step, `${what}, 번갈아`));
    return a;
  };
  const keyOf = (p: (typeof PEOPLE)[number]): Key | undefined => (governed || chance(0.5) ? { keyId: p.actor.id, privateKey: p.key.privateKey } : undefined);

  const intents: string[] = [], sessions: string[] = [], ops: string[] = [], blobs: string[] = [], checkpoints: string[] = [];
  const lines = ["main"], authors = new Map<string, string>(), keys = new Set<string>();
  const intent = async (): Promise<void> => {
    const a = {
      title: pick(["one", "둘 \u{1F600}", "a\nb"]), owner: "human:h", kind: pick(["feature", "bugfix"] as const), priority: pick(["normal", "high"] as const),
      constraints: some(["public API: no break", "x"], 0.4), constraintKinds: maybe(0.3, ["require_tests" as const]), successCriteria: some(["s"], 0.5), allowedScopes: some(["file:src/*"], 0.5),
    };
    intents.push(await all("intent", (r) => r.createIntent(a), { ...a, createdAt: "" }));
  };
  const session = async (): Promise<void> => {
    const a = { intentOid: pick(intents), actor: pick(PEOPLE).actor, summary: pick(["", "s"]), openedEntities: some(["file:a.ts"], 0.5) };
    sessions.push(await all("session", (r) => r.startSession(a), { ...a, toolCalls: [], startedAt: "", baseViewOid: null }));
  };
  const blob = async (size?: number): Promise<void> => {
    const bytes = size === undefined ? Buffer.from(`a\nb${int(4)}\nc\nd\ne${int(3)}\n`) : Buffer.alloc(size, `${int(10)}xyz`);
    blobs.push(await all("blob", (r) => r.putBlob(bytes), { hex: bytes.toString("hex") }));
  };
  const operation = async (): Promise<void> => {
    const by = pick(PEOPLE);
    const path = pick(["a.ts", "a.ts", "b.ts", "src/c d.ts", "한글.md"]);
    const kind = pick(["put_file", "edit_file", "edit_file", "delete_file", "rename_file", "note"] as const);
    const body: OperationBody = { kind };
    if (kind !== "note") body.path = path;
    if (kind === "put_file" || kind === "edit_file") body.blobOid = pick(blobs);
    if (kind === "edit_file" && chance(0.7)) body.baseBlobOid = pick(blobs);
    if (kind === "rename_file") body.fromPath = pick(["a.ts", "b.ts"]);
    const line = maybe(0.5, pick(lines));
    const signWith = keyOf(by);
    const a = {
      sessionOid: pick(sessions), intentOid: pick(intents), actor: by.actor, target: { entityKind: "file" as const, entityId: path }, body,
      declaredPurpose: pick(["", "p", "\u2028"]), causalDeps: some(ops.slice(-6), 0.5), effects: maybe(0.3, { changesBehavior: chance(0.5), reads: ["file:z"] }),
      confidence: maybe(0.3, pick([0, 1])), line, workspace: maybe(0.2, pick(["", "w"])), derivedFrom: maybe(0.1, ops[0] ?? ""), revertOf: maybe(0.1, ops[0] ?? ""),
      coAuthors: maybe(0.2, some([PEOPLE[2]!.actor], 0.5)), private: maybe(0.1, chance(0.5)),
    };
    for (const p of [body.path, body.fromPath]) if (p !== undefined) keys.add(`file:${p}`);
    const oid = await all("operation", (r) => r.proposeOperation({ ...a, signWith }), { ...a, lamport: 0, createdAt: "" }, signWith);
    ops.push(oid);
    authors.set(oid, by.actor.id);
  };
  const evidence = async (): Promise<void> => {
    const by = pick(PEOPLE), signWith = keyOf(by);
    const a = {
      forOps: some(ops, 0.4), kind: pick(["unit_test", "lint", "custom:x"] as const), result: pick(["pass", "fail"] as const), producedBy: by.actor,
      command: maybe(0.5, "npm test"), detail: maybe(0.5, "d"), treeHash: maybe(0.3, pick(["", "0".repeat(64)])), fromUntrustedRunner: maybe(0.2, chance(0.5)),
    };
    // 자기 작업에 스스로 낸 pass 만 뺀다. 신뢰도에 넣는지가 다르다(위의 시험). AI 의 것은 둘 다 넣지 않는다.
    if (a.result === "pass" && by.actor.kind !== "ai_agent") a.forOps = a.forOps.filter((o) => authors.get(o) !== by.actor.id);
    await all("evidence", (r) => r.attachEvidence({ ...a, signWith }), { ...a, createdAt: "" }, signWith);
  };
  const decision = async (): Promise<void> => {
    const by = pick(PEOPLE.slice(2, 4)), signWith = keyOf(by);
    const rejectedOps = some(ops, 0.1);
    // 까닭을 매번 다르게 적는다. 같은 결정을 서명 없이 쓰고 다시 서명해 쓰면 남는 사본이 다르다(위의 시험).
    const a = { conflictId: "c", chosenOps: some(ops, 0.1).filter((o) => !rejectedOps.includes(o)), rejectedOps, reason: `r${step}`, decidedBy: by.actor, futurePolicy: maybe(0.3, "f") };
    await all("decision", (r) => r.recordDecision({ ...a, signWith }), { ...a, createdAt: "" }, signWith);
  };
  const checkpoint = async (): Promise<void> => {
    const [view, workspace] = [pick(lines), maybe(0.3, "w")];
    checkpoints.push(await all("checkpoint", (r) => r.createCheckpoint(view, "s", { workspace }), { view, summary: "s", workspace }));
  };
  const approval = async (): Promise<void> => {
    const by = pick(PEOPLE.slice(2, 4)), signWith = keyOf(by);
    const a = { checkpointOid: pick(checkpoints), by: by.actor.id, verdict: pick(["approve", "request_changes"] as const), reason: maybe(0.5, "r") };
    await all("approval", (r) => r.approve(a.checkpointOid, a.by, a.verdict, { reason: a.reason, signWith }), { ...a, createdAt: "" }, signWith);
  };
  const line = async (): Promise<void> => {
    const [name, from, at] = [`l${lines.length}`, pick(lines), maybe(0.3, pick(checkpoints))];
    await all("line", (r) => r.createLine(name, from, at), { name, from, checkpoint: at });
    lines.push(name);
  };
  const lease = async (): Promise<void> => {
    const a = {
      intentOid: pick(intents), sessionOid: pick(sessions), actor: pick(PEOPLE).actor, mode: pick(["exclusive", "shared"] as const),
      writeScopes: [pick(["file:a.ts", "file:src/*", "file:*", "symbol:a.ts#f", "file:src/c d.ts"]), ...some(["symbol:b.ts#g", "file:src/"], 0.3)] as ScopeRef[],
    };
    const ttlMs = pick([1, 20, 60_000]);
    await all("lease", (r) => r.requestLease({ ...a, ttlMs }), { ...a, acquiredAt: "", expiresAt: "" }, undefined, ttlMs);
  };

  await intent(); await session(); await blob(); await blob();
  if (chance(0.2)) await blob(256 * 1024 + int(3) - 1 + int(2) * 64 * 1024);
  for (let n = 4 + int(20); n > 0; n--) {
    await pick([intent, session, blob, operation, operation, operation, operation, operation, evidence, evidence, decision, lease])();
    if (chance(0.1)) await checkpoint();
    if (governed && checkpoints.length && chance(0.1)) await approval();
    if (checkpoints.length && lines.length < 3 && chance(0.1)) await line();
  }
  // 서명 없이 옮기므로 멤버가 있는 저장소에서는 접을 때 갈린다. 맨 뒤에서만 한다.
  if (ops.length && lines.length > 1) {
    const [op, to, actor] = [pick(ops), pick(lines), pick(PEOPLE).actor];
    keys.add("file:a.ts");
    await all("port", (r) => r.portOp(op, to, actor), { op, line: to, actor });
  }

  const dumps = await Promise.all(dirs.map((dir) => rust<Json>("dump", { dir, keys: [...keys] })));
  assert.deepEqual(dumps[1], dumps[0], `seed ${seed}: Rust 만 쓴 것`);
  assert.deepEqual(dumps[2], dumps[0], `seed ${seed}: 번갈아 쓴 것`);

  // 누가 같은 것을 하고 있는지도 같게 답한다. 잠깐 뒤의 lease 는 Rust 가 지금 시각으로 보므로 빼고 견준다.
  for (const ask of [
    { keys: [...keys], actorId: pick(PEOPLE).actor.id }, { keys: some([...keys], 0.5) }, { sessionOid: pick(sessions) }, { actorId: pick(PEOPLE).actor.id },
    { keys: some([...keys], 0.5), sessionOid: pick(sessions), actorId: pick(PEOPLE).actor.id },
  ]) {
    for (const more of [{}, { acrossLines: true }, { line: pick(lines) }]) {
      const theirs = (w: Json[]): unknown => w.map(({ key, theirs }) => ({ key, theirs })).filter((x) => (x.theirs as unknown[]).length);
      const got = await rust<Json[]>("contention", { dir: dirs[0], roots, keys: [], ...ask, ...more });
      assert.deepEqual(theirs(got), theirs(plain(await repos[0]!.contention({ ...ask, ...more })) as Json[]), `seed ${seed}: ${JSON.stringify({ ...ask, ...more })}`);
    }
  }
}
