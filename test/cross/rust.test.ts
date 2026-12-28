// TS ↔ Rust 교차 왕복 — 두 구현이 같은 `.avcs` 를 읽고 쓰는지 잰다.
//
// 형식이 같다는 주장은 문서가 아니라 여기서 지켜진다: 한쪽이 쓴 저장소를 다른 쪽이 읽고,
// 같은 입력으로 만든 두 저장소의 파일이 바이트까지 같은지 본다. Rust 쪽은
// crates/avcs-store/examples/xcheck.rs 를 한 줄 JSON 으로 부른다.
//
//   npm run cross        (cargo 가 있어야 한다)
import { test, after } from "node:test";
import assert from "node:assert/strict";
import fsp, { cp, mkdir, mkdtemp, readFile, readdir, rm, stat, writeFile } from "node:fs/promises";
import { syncBuiltinESMExports } from "node:module";
import { tmpdir } from "node:os";
import { join, relative } from "node:path";
import { execFile } from "node:child_process";
import { promisify } from "node:util";
import { fileURLToPath } from "node:url";
import { Buffer } from "node:buffer";
import { assertInteropSafe, canonicalize, computeOid } from "../../reference/src/core/canonical.ts";
import { decodeCbor, encodeCbor } from "../../reference/src/core/cbor.ts";
import { generateKeypair, publicKeyFromPrivate, signMessage, verifyMessage } from "../../reference/src/core/identity.ts";
import { ObjectStore } from "../../reference/src/store/objectStore.ts";
import { applyRedactions } from "../../reference/src/store/applyRedactions.ts";
import { listMachineKeys, loadMachineKey, saveMachineKey } from "../../reference/src/api/keystore.ts";
import { Repo } from "../../reference/src/api/repo.ts";
import { pullFromHub } from "../../reference/src/hub/hubClient.ts";
import { startHub } from "../../reference/src/hub/hubServer.ts";
import type { Actor, AnyObject } from "../../reference/src/objects/types.ts";
import { mulberry32, rust } from "./_xcheck.ts";

type Json = Record<string, unknown>;

const scratch = await mkdtemp(join(tmpdir(), "avcs-cross-"));
let dirs = 0;
async function newDir(): Promise<string> {
  const d = join(scratch, String(dirs++));
  await mkdir(d);
  return d;
}
after(async () => {
  await rm(scratch, { recursive: true, force: true });
});

// ── 도구 ────────────────────────────────────────────────────────────────────
const TEXT = ["", "a", "Z", "_c", "10", "é", "e\u0301", "가", "\uE000", "\uFFFD", "😀", "𠀀", "\b\f\n\r\t", "\u0001\u001f\u007f", "\"\\/", "\u2028", "custom:deploy"];
const NUMBERS = [0, 1, -1, 23, 24, 255, 256, 65535, 65536, 2 ** 32 - 1, 2 ** 32, 2 ** 53 - 1, -(2 ** 53 - 1), 2 ** 53, 0.1, -1.5, 1e21, 1.5e300, 1e-6, 1e-7, 5e-324, 123456789.125];

function randomValue(rng: () => number, depth: number): unknown {
  const pick = <T,>(xs: T[]): T => xs[Math.floor(rng() * xs.length)]!;
  const r = rng();
  if (depth === 0 || r < 0.5) {
    if (r < 0.05) return null;
    if (r < 0.1) return rng() < 0.5;
    if (r < 0.2) return pick(NUMBERS);
    if (r < 0.3) {
      // 임의 비트의 배정도 — 지수·자릿수를 고르게 훑는다
      const b = Buffer.alloc(8);
      for (let i = 0; i < 8; i++) b[i] = Math.floor(rng() * 256);
      const n = b.readDoubleBE(0);
      return Number.isFinite(n) ? n : 0;
    }
    return pick(TEXT) + (rng() < 0.3 ? pick(TEXT) : "");
  }
  const n = Math.floor(rng() * 5);
  if (r < 0.7) return Array.from({ length: n }, () => randomValue(rng, depth - 1));
  return Object.fromEntries(Array.from({ length: n }, () => [pick(TEXT) + pick(TEXT), randomValue(rng, depth - 1)]));
}

const hasAstralKey = (v: unknown): boolean =>
  typeof v === "object" && v !== null &&
  (Array.isArray(v) ? v.some(hasAstralKey) : Object.entries(v).some(([k, x]) => /[\u{10000}-\u{10FFFF}]/u.test(k) || hasAstralKey(x)));

async function files(root: string, dir = root): Promise<Map<string, string>> {
  const out = new Map<string, string>();
  for (const e of await readdir(dir, { withFileTypes: true })) {
    const p = join(dir, e.name);
    if (e.isDirectory()) for (const [k, v] of await files(root, p)) out.set(k, v);
    else out.set(relative(root, p), (await readFile(p)).toString("hex"));
  }
  return new Map([...out].sort(([a], [b]) => (a < b ? -1 : 1)));
}

/** 저장소에서 읽히는 것 전부 — Rust 의 `dump` 와 같은 모양. */
async function dump(dir: string, keys: string[]): Promise<Json> {
  const s = new ObjectStore(dir);
  const objects: Json = {};
  for await (const o of s.list()) objects[o.oid as string] = o;
  const index: Json = {};
  for (const k of keys) index[k] = await s.readEntityIndex(k);
  return {
    objects, index,
    oplog: await s.readOpLogEntries(), objlog: await s.readObjLog(),
    refs: Object.fromEntries(await s.listRefs()), head: await s.getHead(),
  };
}

const actor: Actor = { kind: "ai_agent", id: "ai:a", model: "m", name: "이름", email: "a@example.com" };
const at = "2026-01-01T00:00:00.000Z";
const T = "0".repeat(64);
/** 20 가지 타입을 하나 이상씩 — 선택 필드는 채운 것과 비운 것을 섞는다. */
const SAMPLES = [
  { type: "blob", data: "aGk=", encoding: "base64" },
  { type: "blob", data: "", encoding: "base64", chunked: true, chunks: ["blob_ab"] },
  { type: "intent", title: "제목 🚀", owner: "human:h", kind: "feature", priority: "normal", constraints: ["c"], constraintKinds: ["require_tests"], successCriteria: [], allowedScopes: ["file:src/*"], createdAt: at },
  { type: "session", intentOid: "intent_ab", actor, baseViewOid: null, summary: "s\b\f\u0001", openedEntities: [], toolCalls: ["t"], startedAt: at },
  { type: "operation", sessionOid: "session_ab", intentOid: "intent_ab", actor, target: { entityKind: "file", entityId: "a.ts" }, body: { kind: "put_file", path: "a.ts", blobOid: "blob_ab" }, causalDeps: [], declaredPurpose: "p", lamport: 1, createdAt: at },
  { type: "operation", sessionOid: "session_ab", intentOid: "intent_ab", actor, target: { entityKind: "file", entityId: "b.ts" }, body: { kind: "rename_file", path: "b.ts", fromPath: "a.ts" }, causalDeps: ["operation_ab"], declaredPurpose: "q", effects: { reads: ["file:a"], changesBehavior: true }, lamport: 2, createdAt: at, confidence: 1, line: "feature/%\t줄", workspace: "ws\n1", derivedFrom: "operation_cd", coAuthors: [{ kind: "human", id: "human:h" }], private: false },
  { type: "evidence", forOps: ["operation_ab"], kind: "custom:deploy", result: "pass", command: "x", producedBy: actor, createdAt: at, treeHash: T, fromUntrustedRunner: true },
  { type: "decision", conflictId: "c", chosenOps: ["operation_ab"], rejectedOps: [], reason: "r", decidedBy: actor, createdAt: at, futurePolicy: "f" },
  { type: "checkpoint", viewOid: "view_ab", headOps: [], treeHash: T, policyOid: "policy_ab", materializerVersion: "1", evidence: { "custom:가": "pass", unit_test: "fail" }, evidenceBinding: { unit_test: "bound" }, status: "draft", summary: "", createdAt: at },
  { type: "view", name: "main", baseViewOid: null, query: { includeStatuses: ["accepted"], excludeOps: ["operation_ab"], line: "v1" }, createdAt: at },
  { type: "policy", version: "1", actorTrust: ["ai_agent", "ci_bot", "human"], rules: [{ name: "n", when: { opKind: "note", onConflict: true }, effect: { type: "priority", weight: -5 } }, { name: "e", when: {}, effect: { type: "require_evidence", evidence: "lint", result: "pass" } }, { name: "h", when: {}, effect: { type: "require_human" } }, { name: "a", when: {}, effect: { type: "prefer_actor", kind: "human" } }], requireSignedEvidence: true, owners: [{ scope: "file:*", owners: ["human:h"] }], createdAt: at },
  { type: "lease", intentOid: "intent_ab", sessionOid: "session_ab", actor, writeScopes: ["file:a"], mode: "exclusive", acquiredAt: at, expiresAt: at, releasedAt: at },
  { type: "release", checkpointOid: "checkpoint_ab", treeHash: T, sbom: { bomFormat: "CycloneDX", specVersion: "1.5", components: [{ type: "file", name: "a", hash: T }] }, artifacts: [{ type: "npm_tarball", ref: "r" }], evidence: {}, signedBy: ["human:h"], status: "released", version: "1.0.0", supportStatus: "supported", createdAt: at },
  { type: "line", name: "v1", baseLine: null, forkCheckpointOid: null, createdAt: at },
  { type: "protection", view: "main", requiredApprovals: 1, requireOwnerApproval: false, requiredChecks: ["unit_test", "custom:x"], finalizeRole: "maintainer", requireSignedOps: false, requireUpToDate: true, allowForcePush: false, integration: { evidenceMode: "fresh", carryApprovals: true, reserveTtlMs: 1000 }, createdAt: at },
  { type: "integration", view: "main", ticketId: "t", submittedCheckpoint: "checkpoint_ab", baseHead: null, verdict: "conflict", conflictKeys: ["file:a"], by: "hub", createdAt: at },
  { type: "promotion", ops: ["operation_ab"], by: "human:h", createdAt: at },
  { type: "undo", view: "main", ops: [], viewOid: "view_ab", purged: ["blob_cd"], by: "human:h", createdAt: at },
  { type: "approval", checkpointOid: "checkpoint_ab", by: "human:h", verdict: "approve", createdAt: at },
  { type: "approval", checkpointOid: "checkpoint_ab", by: "human:h", verdict: "approve", reason: "r", replaces: "checkpoint_cd", createdAt: at },
  { type: "override", view: "main", waiveChecks: ["lint"], reason: "r", by: "human:h", expiresAt: at, createdAt: at },
  { type: "membership", actorId: "human:h", publicKey: "k", role: "reader", scopes: [], issuedBy: "root", createdAt: at, revokedAt: at },
  { type: "redaction", blobOid: "blob_cd", sha256: T, length: 3, reason: "r", by: "human:h", createdAt: at, sig: { keyId: "k", alg: "ed25519", sig: "AA==" } },
] as unknown as AnyObject[];

const KEYS = ["file:a.ts", "file:한글", "없는 키"];

/** 같은 순서로 같은 것을 쓴다 — `who` 만 다르다. */
async function fill(dir: string, who: "ts" | "rust"): Promise<void> {
  const s = new ObjectStore(dir);
  const ts = who === "ts";
  const [first, ...rest] = SAMPLES;
  if (ts) await s.init(); else await rust("init", { dir });
  const oid = ts ? await s.put(first!) : await rust<string>("put", { dir, object: first });
  if (ts) await s.putMany([...rest, first!]); else await rust("putMany", { dir, objects: [...rest, first] });
  for (const key of [KEYS[0]!, KEYS[1]!, KEYS[0]!])
    if (ts) await s.appendEntityIndex(key, oid); else await rust("index", { dir, key, oid });
  for (const name of ["main", "line:feature/x", "a%2Fb", "w\\x"])
    if (ts) await s.setRef(name, oid); else await rust("setRef", { dir, name, oid });
  if (ts) await s.setHead("feature/x"); else await rust("setHead", { dir, name: "feature/x" });
}

// ── 코덱 ────────────────────────────────────────────────────────────────────
test("무작위 값의 정규 JSON·CBOR·관문 판정이 두 구현에서 같다", async () => {
  const rng = mulberry32(20261224);
  let safe = 0;
  for (let i = 0; i < 4000; i++) {
    const value = randomValue(rng, 4);
    const r = await rust<{ canonical: string; cbor: string; safe: boolean }>("codec", { value });
    const label = JSON.stringify(value);
    let tsSafe = true;
    try { assertInteropSafe(value); } catch { tsSafe = false; }
    assert.equal(r.safe, tsSafe, `관문 판정: ${label}`);
    if (tsSafe) safe++;
    // astral 키는 관문이 막는다 — 막히는 값에서만 두 정렬(UTF-16·코드포인트)이 갈린다.
    if (!hasAstralKey(value)) assert.equal(r.canonical, canonicalize(value), label);
    const cbor = encodeCbor(value).toString("hex");
    assert.equal(r.cbor, cbor, label);
    assert.deepEqual(await rust("decode", { hex: cbor }), decodeCbor(Buffer.from(cbor, "hex")), label);
  }
  assert.ok(safe > 500 && safe < 3900, `통과·거부가 섞여야 잰 것이 있다 (통과 ${safe})`);
});

test("망가진 CBOR 은 두 구현이 똑같이 읽거나 똑같이 거부한다", async () => {
  const rng = mulberry32(7);
  let read = 0;
  for (let i = 0; i < 4000; i++) {
    const bytes = Buffer.from(encodeCbor(SAMPLES[i % SAMPLES.length]));
    for (let n = 1 + Math.floor(rng() * 2); n > 0; n--) bytes[Math.floor(rng() * bytes.length)] = Math.floor(rng() * 256);
    const cut = rng() < 0.2 ? bytes.subarray(0, Math.floor(rng() * bytes.length)) : bytes;
    let want: unknown;
    try { want = { v: JSON.parse(JSON.stringify(decodeCbor(cut))) }; } catch { want = null; }
    const got = await rust("decode", { hex: cut.toString("hex") }).then((v) => ({ v }), () => null);
    assert.deepEqual(got, want, cut.toString("hex"));
    if (want) read++;
  }
  assert.ok(read > 100, `읽히는 것도 있어야 한다 (${read})`);
});

// ── 저장소 ──────────────────────────────────────────────────────────────────
test("TS 가 쓴 저장소를 Rust 가, Rust 가 쓴 저장소를 TS 가 똑같이 읽는다 — 파일도 바이트까지 같다", async () => {
  const [a, b] = [await newDir(), await newDir()];
  await fill(a, "ts");
  await fill(b, "rust");
  const want = await dump(a, KEYS);
  assert.equal(Object.keys(want.objects as Json).length, SAMPLES.length);
  assert.equal(new Set(SAMPLES.map((o) => o.type)).size, 20, "모든 오브젝트 타입을 덮어야 한다");
  assert.deepEqual(await rust("dump", { dir: a, keys: KEYS }), want, "TS 가 쓴 것 → Rust");
  assert.deepEqual(await dump(b, KEYS), want, "Rust 가 쓴 것 → TS");
  assert.deepEqual(await files(b), await files(a), "같은 입력이면 저장소 파일이 바이트까지 같다");
  for (const dir of [a, b]) {
    assert.ok((await new ObjectStore(dir).fsck()).ok);
    assert.equal((await rust<{ ok: boolean }>("fsck", { dir })).ok, true);
    assert.deepEqual(await rust("typedMismatches", { dir }), [], "타입으로 읽었다 되돌려도 내용이 같다");
  }
});

test("한 저장소를 번갈아 쓰고, 어느 쪽이 묶은 팩도 서로 읽는다", async () => {
  const dir = await newDir();
  const s = new ObjectStore(dir);
  await s.init();
  await s.putMany(SAMPLES.slice(0, 8));
  await rust("batch", { dir, objects: SAMPLES.slice(4, 14) });
  assert.ok((await s.pack()).packed > 0);
  await rust("putMany", { dir, objects: SAMPLES.slice(14) });
  assert.ok(await rust<number>("pack", { dir }) > 0);
  const want = await dump(dir, []);
  assert.equal(Object.keys(want.objects as Json).length, SAMPLES.length);
  assert.deepEqual(await rust("dump", { dir }), want);
  assert.ok((await new ObjectStore(dir).fsck()).ok);
  assert.equal((await rust<{ ok: boolean }>("fsck", { dir })).ok, true);

  // 같은 저장소를 각자 묶어도 팩 파일이 같다
  const [a, b] = [await newDir(), await newDir()];
  await fill(a, "ts");
  await cp(a, b, { recursive: true });
  await new ObjectStore(a).pack();
  await rust("pack", { dir: b });
  assert.deepEqual(await files(b), await files(a));
});

test("Rust 가 objlog 에 다시 적은 oid 가 있어도 TS 의 저장소·허브·클라이언트가 그대로 동작한다", async () => {
  const [dir, clone] = [await newDir(), await newDir()];
  await rust("init", { dir });
  const plain = SAMPLES[4]!;
  const signed = { ...plain, sig: { keyId: "ai:a", alg: "ed25519", sig: "AA==" } };
  const oid = await rust<string>("put", { dir, object: plain });
  await rust("putMany", { dir, objects: [signed, SAMPLES[0]] });
  const raw = async (): Promise<string[]> => (await readFile(join(dir, ".avcs", "objlog"), "utf8")).split("\n").filter(Boolean);
  const once = [oid, computeOid("blob", SAMPLES[0]! as unknown as Json)];
  assert.deepEqual((await raw()).filter((o) => o === oid).length, 2, "사본이 바뀌면 한 번 더 적힌다");

  const s = new ObjectStore(dir);
  assert.deepEqual(await s.readObjLog(), once);
  assert.deepEqual(await rust("dump", { dir }), await dump(dir, []));
  assert.ok((await s.fsck()).ok);
  assert.equal((await rust<{ ok: boolean }>("fsck", { dir })).ok, true);

  await Repo.init(clone);
  const hub = await startHub({ repoDir: dir, port: 0 });
  try {
    const sync = async (since: number): Promise<{ oids: string[]; cursor: number }> =>
      (await fetch(`${hub.url}/sync?since=${since}`)).json() as Promise<{ oids: string[]; cursor: number }>;
    const { oids, cursor } = await sync(0);
    assert.equal(new Set(oids).size, oids.length);
    assert.equal(cursor, oids.length);
    await pullFromHub(clone, hub.url);
    const have = new ObjectStore(clone);
    for (const o of once) assert.ok(await have.has(o));
    // 따라잡은 뒤에 온 것도 빠지지 않는다.
    await rust("putMany", { dir, objects: [plain, SAMPLES[2]] });
    const added = computeOid("intent", SAMPLES[2]! as unknown as Json);
    assert.deepEqual((await sync(cursor)).oids, [added]);
    await pullFromHub(clone, hub.url);
    assert.ok(await have.has(added));
  } finally {
    await hub.close();
  }
});

test("옛 형식 — JSON 오브젝트, 맨 oid 로그 줄, 관문 이전의 부동소수", async () => {
  const dir = await newDir();
  const s = new ObjectStore(dir);
  await s.init();
  const old = { ...SAMPLES[5]!, confidence: 0.85 } as AnyObject;
  const oid = computeOid(old.type, old as unknown as Json);
  const shard = join(dir, ".avcs", "objects", oid.slice(10, 12));
  await mkdir(shard, { recursive: true });
  await writeFile(join(shard, `${oid}.json`), JSON.stringify({ ...old, oid }));
  await writeFile(join(dir, ".avcs", "oplog"), `${oid}\n`);
  assert.deepEqual(await rust("dump", { dir }), await dump(dir, []));
  assert.equal((await rust<{ ok: boolean }>("fsck", { dir })).ok, true, "0.85 가 JS 표기로 해시돼야 한다");
  assert.deepEqual(await rust("typedMismatches", { dir }), []);
});

test("손상을 두 구현이 같은 자리에서 찾고, 로그 재구축 결과도 같다", async () => {
  const a = await newDir();
  await fill(a, "ts");
  const oids = (await new ObjectStore(a).listOids()).sort();
  const file = (oid: string): string => join(a, ".avcs", "objects", oid.slice(oid.indexOf("_") + 1).slice(0, 2), `${oid}.json`);
  await writeFile(file(oids[0]!), Buffer.from([0xa1]));
  await writeFile(file(oids[1]!), await readFile(file(oids[2]!)));
  await writeFile(file(oids[3]!), "");
  const ts = await new ObjectStore(a).fsck();
  const rs = await rust<{ corrupt: { oid: string }[]; objectsChecked: number }>("fsck", { dir: a });
  assert.deepEqual(rs.corrupt.map((c) => c.oid).sort(), oids.slice(0, 2).concat(oids[3]!).sort());
  assert.deepEqual(ts.corrupt.map((c) => c.oid).sort(), rs.corrupt.map((c) => c.oid).sort());
  assert.equal(rs.objectsChecked, ts.objectsChecked);

  const [b, c] = [await newDir(), await newDir()];
  await fill(b, "ts");
  await rm(join(b, ".avcs", "oplog"));
  await cp(b, c, { recursive: true });
  await new ObjectStore(b).fsck({ rebuild: true });
  await rust("fsck", { dir: c, rebuild: true });
  assert.deepEqual(await files(c), await files(b));
});

test("redaction 을 적용한 결과가 같다 — 멤버십이 없으면 Rust 는 적용하지 않는다", async () => {
  const [root, admin, mallory] = [generateKeypair(), generateKeypair(), generateKeypair()];
  const roots = [root.publicKey];
  for (const governed of [false, true]) {
    const a = await newDir();
    const s = new ObjectStore(a);
    await s.init();
    const blobs: string[] = [];
    for (const data of ["c2VjcmV0", "b3RoZXI=", "a2VlcA=="]) blobs.push(await s.put({ type: "blob", data, encoding: "base64" }));
    if (governed) {
      const m = { type: "membership", actorId: "human:a", publicKey: admin.publicKey, role: "admin", issuedBy: "root", createdAt: at } as const;
      const sig = signMessage(root.privateKey, computeOid("membership", m as unknown as Json));
      await s.put({ ...m, sig: { keyId: "root", alg: "ed25519", sig } });
    }
    const targets = [[blobs[0]!, admin], [blobs[1]!, mallory], [`blob_${"f".repeat(32)}`, admin]] as const;
    for (const [blobOid, key] of targets) {
      const red = { type: "redaction", blobOid, sha256: T, length: 1, reason: "유출", by: "human:a", createdAt: at } as const;
      const sig = signMessage(key.privateKey, computeOid("redaction", red as unknown as Json));
      await s.put({ ...red, sig: { keyId: "human:a", alg: "ed25519", sig } });
    }
    const b = await newDir();
    await cp(a, b, { recursive: true });
    const n = await applyRedactions(s);
    assert.equal(n, governed ? 2 : 3);
    const before = await files(b);
    // admin 이 없으면 확인할 수 있는 서명도 없다 — 일부러 TS 와 다르게 한 것.
    assert.equal(await rust("redact", { dir: b, roots }), governed ? n : 0);
    assert.deepEqual(await files(b), governed ? await files(a) : before);
    assert.equal(await rust("redact", { dir: a, roots }), 0, "상대가 이미 적용한 것은 다시 하지 않는다");
  }
});

test("TS 가 묶은 팩이 망가져도 Rust 가 읽을 수 있는 것을 옮기고, 다시 받은 뒤에는 두 구현이 모두 읽는다", async () => {
  const [root, admin] = [generateKeypair(), generateKeypair()];
  const roots = [root.publicKey];
  const m = { type: "membership", actorId: "human:a", publicKey: admin.publicKey, role: "admin", issuedBy: "root", createdAt: at } as const;
  const signed = (body: Json): Json => ({
    ...body, sig: { keyId: "root", alg: "ed25519", sig: signMessage(root.privateKey, computeOid("membership", body)) },
  });
  const objects = [
    signed(m as unknown as Json), signed({ ...m, revokedAt: at }),
    ...[1, 2, 3].map((n) => ({ type: "note", n })),
  ] as unknown as AnyObject[];
  for (const cut of ["끝", "가운데", "색인"]) {
    const dir = await newDir();
    const s = new ObjectStore(dir);
    await s.init();
    const oids: string[] = [];
    for (const o of objects) oids.push(await s.put(o));
    await s.pack();
    const packs = join(dir, ".avcs", "packs");
    const names = (await readdir(packs)).sort();
    const file = join(packs, names.find((n) => n.endsWith(cut === "색인" ? ".idx" : ".pack"))!);
    const whole = await readFile(file);
    const broken = Buffer.from(whole);
    if (cut === "가운데") broken.fill(0xff, whole.length >> 1, (whole.length >> 1) + 20);
    await writeFile(file, cut === "가운데" ? broken : broken.subarray(0, whole.length - 20));
    const before = await Promise.all(names.map((n) => readFile(join(packs, n))));
    assert.notDeepEqual(await rust("open", { dir, roots }), { usable: true, noAdmin: true });

    type Done = { setAside: number; memberships: string[]; missing: string[]; unconfirmed: string[]; unnamed: string[] };
    const first = await rust<Done>("salvage", { dir, roots, giveUp: [] });
    if (first.memberships.length + first.missing.length + first.unnamed.length > 0) {
      assert.equal(first.setAside, 0, "빠진 것이 있으면 그대로 둔다");
      await rust("putMany", { dir, roots, objects });
      const next = await rust<Done>("salvage", { dir, roots, giveUp: first.unnamed });
      assert.deepEqual([next.setAside, next.memberships, next.missing, next.unconfirmed, next.unnamed], [2, [], [], [], []], cut);
    }
    assert.deepEqual(await rust("open", { dir, roots }), { usable: true, noAdmin: true }, cut);
    const kept = join(dir, ".avcs", "damaged");
    assert.deepEqual(await Promise.all(names.map((n) => readFile(join(kept, n)))), before, "원본은 그대로 남는다");
    const again = new ObjectStore(dir);
    for (const [n, oid] of oids.entries()) assert.deepEqual((await again.get(oid) as unknown as Json).sig, (objects[n] as unknown as Json).sig);
    assert.equal((await again.fsck()).ok, true);
  }
});

test("두 구현이 번갈아 묶어도 새 팩은 언제나 맨 뒤 번호이고 앞의 팩은 그대로다", async () => {
  for (const first of [0, 7]) {
    const [dir, roots] = [await newDir(), [generateKeypair().publicKey]];
    const s = new ObjectStore(dir);
    await s.init();
    const packs = join(dir, ".avcs", "packs");
    const oids: string[] = [];
    for (let n = 0; n < 6; n++) {
      const before = n === 0 ? new Map<string, string>() : await files(packs);
      oids.push(await s.put({ type: "note", n } as unknown as AnyObject));
      assert.equal(n % 2 === 0 ? (await s.pack()).packed : await rust<number>("pack", { dir }), 1);
      if (n === 0) {
        for (const ext of ["pack", "idx"]) await fsp.rename(join(packs, `pack-0.${ext}`), join(packs, `pack-${first}.${ext}`));
        continue;
      }
      const after = await files(packs);
      for (const [name, bytes] of before) assert.equal(after.get(name), bytes, name);
      assert.deepEqual([...after.keys()].filter((name) => !before.has(name)).sort(), [`pack-${first + n}.idx`, `pack-${first + n}.pack`]);
    }
    const again = new ObjectStore(dir);
    for (const oid of oids) assert.ok(await again.get(oid));
    assert.equal((await again.fsck()).ok, true);
    assert.deepEqual(await rust("open", { dir, roots }), { usable: true, noAdmin: true });
  }
});

test("두 구현이 팩을 번호순으로 읽는다", async () => {
  // 앞의 것부터 — 번호 꼴이 아닌 이름은 길이, 그다음 바이트 순서다
  const names = [
    "가", "old", "pack-0", "pack-1", "pack-2", "pack-9", "pack-a", "\uE000가", "😀가", "pack-007", "pack-10", "pack-11", "pack-99",
    "pack-100", "pack-1.old", "pack-1000",
  ].map((name) => ({ name, bytes: Buffer.from(name) }))
    .sort((a, b) => a.bytes.length - b.bytes.length || Buffer.compare(a.bytes, b.bytes)).map(({ name }) => name);
  const numbers = names.filter((name) => /^pack-(0|[1-9]\d*)$/.test(name)).map((name) => Number(name.slice(5)));
  assert.deepEqual(numbers, [0, 1, 2, 9, 10, 11, 99, 100, 1000]);

  // 팩마다 같은 기록이 서명만 다르게 들어 있다
  const objects = SAMPLES.filter((o) => o.type !== "blob");
  const dir = await newDir();
  await new ObjectStore(dir).init();
  const packs = join(dir, ".avcs", "packs");
  await mkdir(packs, { recursive: true });
  for (const name of names) {
    const one = await newDir();
    const s = new ObjectStore(one);
    await s.init();
    await s.putMany(objects.map((o) => ({ ...o, sig: { keyId: name, alg: "ed25519", sig: "AA==" } }) as unknown as AnyObject));
    assert.equal((await s.pack()).packed, objects.length);
    for (const ext of ["pack", "idx"]) await cp(join(one, ".avcs", "packs", `pack-0.${ext}`), join(packs, `${name}.${ext}`));
  }
  const oids = objects.map((o) => computeOid(o.type, o as unknown as Json)).sort();
  for (const newest of names.toReversed()) {
    const seen = await rust<{ objects: Record<string, { sig: { keyId: string } }> }>("dump", { dir });
    const s = new ObjectStore(dir);
    const listed = new Map<string, unknown>();
    for await (const o of s.list()) listed.set(o.oid as string, o);
    assert.deepEqual([...listed.keys()].sort(), oids);
    assert.deepEqual(Object.keys(seen.objects).sort(), oids);
    for (const oid of oids) {
      const got = await s.get(oid) as unknown as { sig: { keyId: string } };
      assert.equal(got.sig.keyId, newest, oid);
      assert.deepEqual(got, seen.objects[oid]);
      assert.deepEqual(got, listed.get(oid));
    }
    for (const ext of ["pack", "idx"]) await rm(join(packs, `${newest}.${ext}`));
  }
});

test("Rust 가 나눠 묶은 저장소를 TS 가 읽고 이어서 묶는다", async () => {
  const [dir, roots] = [await newDir(), [generateKeypair().publicKey]];
  const s = new ObjectStore(dir);
  await s.init();
  const oids: string[] = [];
  let parts = 0;
  const put = async (from: number): Promise<void> => {
    for (let n = from; n < from + 20; n++) oids.push(await s.put({ type: "note", n, text: "x".repeat(n % 7 === 0 ? 3000 : 50) } as unknown as AnyObject));
  };
  const check = async (): Promise<void> => {
    const again = new ObjectStore(dir);
    for (const oid of oids) assert.ok(await again.get(oid));
    assert.equal((await again.fsck()).ok, true);
    assert.deepEqual(await rust("open", { dir, roots }), { usable: true, noAdmin: true });
  };
  for (let round = 0; round < 3; round++) {
    await put(round * 40);
    for (let more = true; more; parts++) {
      ({ more } = await rust<{ more: boolean }>("packUpTo", { dir, roots, most: 1000, ...(round === 2 ? { objects: 3 } : {}) }));
      await check();
      if (round === 1 && parts % 3 === 0) break; // the reference goes on in the middle
    }
    const before = await files(join(dir, ".avcs", "packs"));
    await put(round * 40 + 20);
    assert.ok((await s.pack()).packed >= 20);
    const after = await files(join(dir, ".avcs", "packs"));
    for (const [name, bytes] of before) assert.equal(after.get(name), bytes, name);
    await check();
  }
  assert.ok(parts > 10, String(parts));
});

/** crates/README.md 의 「백업에서 팩을 되돌릴 때」 — `from` 의 팩을 `packs` 에 넣는다. */
async function restore(packs: string, from: string): Promise<void> {
  const read = async (file: string): Promise<string | null> => {
    const hex = await readFile(file, "hex").catch(() => null);
    return file.endsWith(".pack") && hex === "" ? null : hex; // 빈 팩은 없는 것으로 본다
  };
  const place = async (n: number, to: number): Promise<void> => {
    for (const ext of ["pack", "idx"]) await cp(join(from, `pack-${n}.${ext}`), join(packs, `pack-${to}.${ext}`));
  };
  const differ: number[] = [];
  for (const name of (await readdir(from)).filter((f) => f.endsWith(".pack")).sort()) {
    const n = Number(/\d+/.exec(name)![0]);
    let same = true;
    for (const ext of ["pack", "idx"]) {
      const now = await read(join(packs, `pack-${n}.${ext}`));
      same &&= now === null || now === await read(join(from, `pack-${n}.${ext}`));
    }
    if (same) await place(n, n);
    else differ.push(n);
  }
  const free = async (n: number, exts: string[]): Promise<boolean> => {
    const names = await readdir(packs);
    return exts.every((ext) => !names.includes(`pack-${n}.${ext}`));
  };
  for (const n of differ) {
    let to = 0;
    while (!(await free(to, ["pack", "idx"]))) to++;
    await place(n, to);
  }
  const last = Math.max(...(await readdir(packs)).map((f) => Number(/\d+/.exec(f)![0])));
  for (let n = 0; n < last; n++) if (await free(n, ["pack"])) await writeFile(join(packs, `pack-${n}.pack`), "");
}

test("백업의 팩을 안내대로 되돌린 뒤 TS 가 묶어도 두 구현이 모두 읽는다", async () => {
  const [root, admin] = [generateKeypair(), generateKeypair()];
  const roots = [root.publicKey];
  const m = { type: "membership", actorId: "human:a", publicKey: admin.publicKey, issuedBy: "r", role: "admin", createdAt: "2026-01-02" };
  const signed = (body: Json): AnyObject => ({
    ...body, sig: { keyId: "root", alg: "ed25519", sig: signMessage(root.privateKey, computeOid("membership", body)) },
  }) as unknown as AnyObject;
  const revocation = { ...m, revokedAt: "2026-01-03" };
  const [dir, other] = [await newDir(), await newDir()];
  const s = new ObjectStore(dir);
  await s.init();
  const packs = join(dir, ".avcs", "packs");
  const backup = join(other, "backup");
  const oids: string[] = [];
  const objects = [signed(m), signed(revocation), ...[2, 3, 4, 5, 6].map((n) => ({ type: "note", n }) as unknown as AnyObject)];
  for (const [n, o] of objects.entries()) {
    oids.push(await s.put(o));
    assert.equal((await s.pack()).packed, 1);
    if (n === 2) await cp(packs, backup, { recursive: true });
  }
  // 백업에 없는 팩 둘이 사라지고, 백업에 있는 번호 하나는 다른 팩이 쓰고 있다
  for (const n of [1, 3, 5]) for (const ext of ["pack", "idx"]) await rm(join(packs, `pack-${n}.${ext}`));
  const elsewhere = new ObjectStore(other);
  await elsewhere.init();
  await elsewhere.put(revocation as unknown as AnyObject);
  await elsewhere.pack();
  for (const ext of ["pack", "idx"]) await cp(join(other, ".avcs", "packs", `pack-0.${ext}`), join(packs, `pack-1.${ext}`));

  await restore(packs, backup);
  assert.deepEqual((await readdir(packs)).filter((f) => f.endsWith(".pack")).length, 7);
  assert.deepEqual(await rust("open", { dir, roots }), { usable: true, noAdmin: true });
  const kept = oids.filter((_, n) => n !== 3 && n !== 5);
  for (let n = 7; n < 9; n++) {
    const before = await files(packs);
    const ts = new ObjectStore(dir);
    kept.push(await ts.put({ type: "note", n } as unknown as AnyObject));
    assert.ok((await ts.pack()).packed > 0);
    const after = await files(packs);
    for (const [name, bytes] of before) assert.equal(after.get(name), bytes, name);
    const again = new ObjectStore(dir);
    for (const oid of kept) assert.ok(await again.get(oid));
    assert.ok((await again.get(oids[1]!) as unknown as Json).sig, "TS 가 서명된 폐기를 읽는다");
    assert.deepEqual(await rust("open", { dir, roots }), { usable: true, noAdmin: true });
    const seen = await rust<{ objects: Record<string, Json> }>("dump", { dir });
    for (const oid of kept) assert.ok(seen.objects[oid]);
    assert.ok(seen.objects[oids[1]!]!.sig, "Rust 가 서명된 폐기를 읽는다");
  }
});

test("Rust 가 치워 둔 팩을 되돌리면 두 구현이 모두 읽는다", async () => {
  const [dir, roots] = [await newDir(), [generateKeypair().publicKey]];
  const s = new ObjectStore(dir);
  await s.init();
  const oids = await s.putMany([1, 2, 3].map((n) => ({ type: "note", n })) as unknown as AnyObject[]);
  const at = (...p: string[]): string => join(dir, ".avcs", ...p);
  const { rename } = fsp;
  let cleaned = 0;
  fsp.rename = async (from, to) => {
    await rename(from, to);
    if (String(to) !== at("packs", "pack-0.pack")) return;
    await rm(at("locks", "pack.lock"), { recursive: true });
    assert.deepEqual(await rust("open", { dir, roots }), { usable: true, noAdmin: true });
    cleaned++;
  };
  syncBuiltinESMExports();
  try {
    assert.equal((await s.pack()).packed, 3);
  } finally {
    fsp.rename = rename;
    syncBuiltinESMExports();
  }
  assert.equal(cleaned, 1);
  assert.equal((await rust<{ usable: boolean }>("open", { dir, roots })).usable, false);
  await cp(at("damaged", "pack-0.pack"), at("packs", "pack-0.pack"));
  assert.deepEqual(await rust("open", { dir, roots }), { usable: true, noAdmin: true });
  const again = new ObjectStore(dir);
  for (const { oid } of oids) assert.ok(await again.get(oid));
  assert.equal((await again.fsck()).ok, true);
});

test("Rust 가 팩을 치운 저장소를 TS 가 묶어도 다른 팩은 그대로다", async () => {
  const [dir, roots] = [await newDir(), [generateKeypair().publicKey]];
  const s = new ObjectStore(dir);
  await s.init();
  const oids: string[] = [];
  const add = async (n: number): Promise<void> => {
    oids.push(await s.put({ type: "note", n } as unknown as AnyObject));
    assert.ok((await s.pack()).packed > 0);
  };
  for (const n of [1, 2, 3]) await add(n);
  const packs = join(dir, ".avcs", "packs");
  await writeFile(join(packs, "pack-0.pack"), Buffer.alloc(9, 0xff));
  await rust("putMany", { dir, objects: [{ type: "note", n: 1 }] });
  const first = await rust<{ unnamed: string[]; missing: string[]; unconfirmed: string[] }>("salvage", { dir, roots, giveUp: [] });
  await rust("salvage", { dir, roots, giveUp: [...first.unnamed, ...first.missing, ...first.unconfirmed] });
  await rm(join(packs, "pack-0.pack"));
  assert.deepEqual(await rust("open", { dir, roots }), { usable: true, noAdmin: true });
  const before = await files(packs);
  await add(4);
  const after = await files(packs);
  for (const [name, bytes] of before) assert.equal(after.get(name), bytes, name);
  const again = new ObjectStore(dir);
  for (const oid of oids) assert.ok(await again.get(oid));
  assert.deepEqual(await rust("open", { dir, roots }), { usable: true, noAdmin: true });
});

test("Rust 가 팩을 치우다 어디서 멈췄든 TS 가 바로 묶어도 잃는 것이 없다", async () => {
  const top = await newDir();
  const args = ["test", "--locked", "-q", "-p", "avcs-store", "--lib", "leave_stores_that_were_stopped", "--", "--ignored"];
  await promisify(execFile)("cargo", args, { env: { ...process.env, AVCS_STOPS: top }, cwd: fileURLToPath(new URL("../..", import.meta.url)) });
  let stops = 0;
  for (const scene of await readdir(top)) {
    const oids = (await readFile(join(top, scene, "oids"), "utf8")).split("\n");
    for (const stop of await readdir(join(top, scene, "stops"))) {
      const dir = join(top, scene, "stops", stop);
      const at = (...p: string[]): string => join(dir, ".avcs", ...p);
      await rm(at("locks"), { recursive: true, force: true });
      const before = [await files(at("packs")), await files(at("damaged")).catch(() => new Map<string, string>())];
      const s = new ObjectStore(dir);
      const added = await s.put({ type: "note", stop } as unknown as AnyObject);
      assert.ok((await s.pack()).packed > 0);
      const after = [await files(at("packs")), await files(at("damaged")).catch(() => new Map<string, string>())];
      for (const [n, was] of before.entries())
        for (const [name, bytes] of was) assert.equal(after[n]!.get(name), bytes, `${scene} ${stop} ${name}`);
      const again = new ObjectStore(dir);
      for (const oid of [...oids, added]) assert.ok(await again.get(oid), `${scene} ${stop} ${oid}`);
      stops++;
    }
  }
  assert.ok(stops >= 30, String(stops));
});

test("잠금은 두 구현 사이에서도 서로를 막는다", async () => {
  const dir = await newDir();
  const s = new ObjectStore(dir);
  await s.init();
  const counter = join(dir, "counter");
  await writeFile(counter, "0");
  const times = 60;
  const other = rust("increment", { dir, times });
  for (let i = 0; i < times; i++) {
    await s.withLock("a/b", async () => {
      const n = Number(await readFile(counter, "utf8"));
      await new Promise((r) => setTimeout(r, 1));
      await writeFile(counter, String(n + 1));
    });
  }
  await other;
  assert.equal(await readFile(counter, "utf8"), String(2 * times), "잃어버린 갱신이 있으면 잠금이 겹친 것이다");
});

test("포인터 파일(.avcs)이 같은 저장소를 가리킨다", async () => {
  const dir = await newDir();
  await new ObjectStore(join(dir, "main")).init();
  for (const [name, text] of [["rel", "avcsdir: ../main/.avcs\n"], ["abs", `# c\r\navcsdir:\t${join(dir, "main", ".avcs")} \r\n`], ["bad", "nothing here"]]) {
    const linked = join(dir, name!);
    await mkdir(join(linked, "deep"), { recursive: true });
    await writeFile(join(linked, ".avcs"), text!);
    assert.equal(await rust("storeDir", { dir: linked }), ObjectStore.resolveStoreDir(linked), name);
    assert.equal(await rust("root", { dir: join(linked, "deep") }), ObjectStore.findRepoRoot(join(linked, "deep")), name);
  }
});

test("TS CLI 계층이 만든 실제 저장소를 Rust 가 검사하고 전부 타입으로 읽는다", async () => {
  const dir = await newDir();
  const repo = await Repo.init(dir);
  await writeFile(join(dir, "a.txt"), "하나\n둘\n");
  await repo.commitWorkingTree(dir, { message: "seed", actor });
  await writeFile(join(dir, "a.txt"), "하나\n셋\n");
  await repo.commitWorkingTree(dir, { message: "edit", actor });
  const r = await rust<{ ok: boolean; objectsChecked: number }>("fsck", { dir });
  assert.ok(r.ok && r.objectsChecked >= 6, JSON.stringify(r));
  assert.deepEqual(await rust("typedMismatches", { dir }), []);
  assert.deepEqual(await rust("dump", { dir }), JSON.parse(JSON.stringify(await dump(dir, []))));
});

// ── 신원 ────────────────────────────────────────────────────────────────────
test("서명과 키가 서로 통하고, 이상한 입력에도 검증 판정이 같다", async () => {
  const [a, b] = [generateKeypair(), await rust<{ publicKey: string; privateKey: string }>("keygen")];
  for (const { publicKey, privateKey } of [a, b]) {
    const sig = signMessage(privateKey, "operation_ab 한글");
    assert.equal(await rust("sign", { privateKey, message: "operation_ab 한글" }), sig);
    assert.equal(await rust("publicKey", { privateKey }), publicKeyFromPrivate(privateKey));
    assert.equal(publicKeyFromPrivate(privateKey), publicKey);
  }
  const message = "operation_ab";
  const sig = signMessage(a.privateKey, message);
  const raw = Buffer.from(sig, "base64");
  const highS = Buffer.from(raw); // S 에 군 위수 L 을 더한 것 — 같은 서명의 다른 표기라 거부돼야 한다
  let carry = 0n;
  const L = 2n ** 252n + 27742317777372353535851937790883648493n;
  for (let i = 0, l = L; i < 32; i++, l >>= 8n) { const x = BigInt(raw[32 + i]!) + (l & 255n) + carry; highS[32 + i] = Number(x & 255n); carry = x >> 8n; }
  const sigs = [sig, sig.replace(/=+$/, ""), sig.replaceAll("+", "-").replaceAll("/", "_"), ` ${sig.slice(0, 40)}\n${sig.slice(40)} `, `${sig.slice(0, 9)}*${sig.slice(9)}`, `${sig}AAAA`, `${sig}=`, `=${sig}`, `${sig.slice(0, 20)}=${sig.slice(20)}`, sig.slice(4), "", "가나다", highS.toString("base64"), Buffer.alloc(64).toString("base64")];
  const small = Buffer.concat([Buffer.from("302a300506032b6570032100", "hex"), Buffer.from([1, ...new Array(31).fill(0)])]).toString("base64");
  const pems = [a.publicKey, b.publicKey, a.publicKey.trimEnd(), a.publicKey.replaceAll("\n", "\r\n"), "", a.privateKey, `-----BEGIN PUBLIC KEY-----\n${small}\n-----END PUBLIC KEY-----\n`];
  let valid = 0;
  for (const publicKey of pems) for (const s of sigs) {
    const want = verifyMessage(publicKey, message, s);
    if (want) valid++;
    assert.equal(await rust("verify", { publicKey, message, sig: s }), want, JSON.stringify({ publicKey, s }));
  }
  assert.ok(valid >= 4, `검증되는 조합이 있어야 한다 (${valid})`);
});

test("키 파일을 서로 읽는다", async () => {
  const home = await newDir();
  const [a, b] = [generateKeypair().privateKey, generateKeypair().privateKey];
  await saveMachineKey({ actorId: "human:ts", privateKey: a, actorKind: "human" }, home);
  const path = await rust<string>("saveKey", { home, key: { actorId: "ci:rs", privateKey: b, actorKind: "ci_bot" } });
  assert.equal(await loadMachineKey("ci:rs", home), b);
  assert.deepEqual(await rust("loadKey", { home, actorId: "human:ts" }), { actorId: "human:ts", privateKey: a, actorKind: "human" });
  assert.deepEqual(await rust("listKeys", { home }), await listMachineKeys(home));
  assert.equal(await readFile(path, "utf8"), JSON.stringify({ actorId: "ci:rs", privateKey: b, actorKind: "ci_bot" }));
  if (process.platform !== "win32") assert.equal((await stat(path)).mode & 0o777, 0o600);
});
