// TS ↔ Rust 허브 클라이언트 — 같은 TS 허브에 같은 것을 올리고 받으면 결과가 같아야 한다.
import { after, before, test } from "node:test";
import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { Repo } from "../../reference/src/api/repo.ts";
import { generateKeypair } from "../../reference/src/core/identity.ts";
import { pullFromHub, pushToHub } from "../../reference/src/hub/hubClient.ts";
import { startHub } from "../../reference/src/hub/hubServer.ts";
import type { Actor, RoleName } from "../../reference/src/objects/types.ts";

const run = promisify(execFile);
const top = fileURLToPath(new URL("../..", import.meta.url));
before(() => run("cargo", ["build", "--locked", "-q", "-p", "avcs-hub", "--example", "hubcheck"], { cwd: top }));

type Answer = Record<string, any>;
/** Rust 클라이언트로 한 가지를 한다. */
async function rust(cmd: "pull" | "push", dir: string, url: string, more: Answer = {}): Promise<Answer> {
  const args = JSON.stringify({ cmd, dir, url, ...more });
  const { stdout } = await run(join(top, "target/debug/examples/hubcheck"), [args], { maxBuffer: 1 << 26 });
  return JSON.parse(stdout) as Answer;
}

const scratch = await mkdtemp(join(tmpdir(), "avcs-cross-hub-"));
after(() => rm(scratch, { recursive: true, force: true }));
let next = 0;
const dir = (): string => join(scratch, String(next++));

const root = { keyId: "root", ...generateKeypair() };
const key = generateKeypair();
const actor: Actor = { kind: "human", id: "human:a" };
const signWith = { keyId: actor.id, privateKey: key.privateKey };

const admit = (repo: Repo, role: RoleName): Promise<string> =>
  repo.registerMembership({ actorId: actor.id, publicKey: key.publicKey, role, actorKind: "human", root });

/** 멤버십·정책·작업·착지한 워크스페이스가 든 저장소. */
async function seed(): Promise<{ repo: Repo; at: string }> {
  const at = dir();
  const repo = await Repo.init(at);
  await admit(repo, "admin");
  const intentOid = await repo.createIntent({ title: "한글 \u2028 😀", owner: actor.id });
  const sessionOid = await repo.startSession({ intentOid, actor });
  const by = { sessionOid, intentOid, actor, signWith, declaredPurpose: "p" };
  for (let n = 0; n < 14; n++) await repo.proposeFileWrite({ ...by, path: `f${n % 5}.txt`, content: `${n}\n` });
  await repo.proposeFileWrite({ ...by, path: "ws.txt", content: "ws\n", workspace: "w" });
  await repo.landWorkspace("w");
  await repo.createCheckpoint("main", "c");
  return { repo, at };
}

/** 저장소에서 두 구현이 같아야 하는 것. */
async function state(at: string): Promise<Answer> {
  const repo = await Repo.open(at);
  const view = await repo.materialize("main");
  // 여는 쪽이 만드는 기본 뷰에는 만든 때가 들어간다.
  const oids = (await repo.store.listOids()).filter((oid) => !oid.startsWith("view_")).sort();
  const refs = [...await repo.store.listRefs()].filter(([name]) => !name.startsWith("view:")).sort();
  return { oids, refs, landed: await repo.landedWorkspaces(), treeHash: view.treeHash };
}

test("올리고 받은 것이 TS 와 같다", async () => {
  const { at } = await seed();
  const hubs = [dir(), dir()];
  const results: Answer[] = [];
  for (const [n, repoDir] of hubs.entries()) {
    // 멤버만 쓸 수 있는 허브. 멤버십은 운영자가 미리 넣는다.
    await admit(await Repo.init(repoDir), "admin");
    const hub = await startHub({ repoDir, port: 0, gated: true, auth: { required: true } });
    try {
      const [byTs, byRust] = [dir(), dir()];
      if (n === 0) await pushToHub(at, hub.url, signWith);
      else {
        const unsigned = await rust("push", at, hub.url);
        assert.match(unsigned.err, /401/);
        const pushed = await rust("push", at, hub.url, signWith);
        // 멤버십과 정책은 이 허브의 운영자만 넣는다.
        assert.equal(pushed.refused, 2, JSON.stringify(pushed));
        assert.equal((await rust("push", at, hub.url, signWith)).pushed, 0);
        const ledger = JSON.parse(await readFile(join(at, ".avcs/pushed-ops.json"), "utf8")) as Record<string, string[]>;
        assert.equal(Object.values(ledger).filter((urls) => urls.includes(hub.url)).length, 15);
      }
      const ts = await pullFromHub(byTs, hub.url, signWith);
      const rs = await rust("pull", byRust, hub.url, { ...signWith, roots: [root.publicKey] });
      assert.deepEqual([rs.pulled, rs.maxLamport], [ts.pulled, ts.maxLamport], JSON.stringify(rs));
      assert.deepEqual([rs.unusable, rs.missing, rs.withheld], [[], [], []]);
      const cursors = await Promise.all([byTs, byRust].map((d) => readFile(join(d, ".avcs/sync-cursors.json"), "utf8")));
      assert.deepEqual(JSON.parse(cursors[1]!), JSON.parse(cursors[0]!));
      // 색인까지 같다.
      const index = await Promise.all([byTs, byRust].map(async (d) => (await (await Repo.open(d)).store.readEntityIndex("file:f0.txt")).sort()));
      assert.equal(index[0]!.length, 3);
      assert.deepEqual(index[1], index[0]);
      results.push(await state(byTs), await state(byRust));
      assert.equal((await rust("pull", byRust, hub.url, { roots: [root.publicKey] })).pulled, 0);
    } finally {
      await hub.close();
    }
  }
  const [tsHubTs, tsHubRust, rustHubTs, rustHubRust] = results as [Answer, Answer, Answer, Answer];
  assert.deepEqual(tsHubTs.landed, ["w"]);
  assert.deepEqual(tsHubRust, tsHubTs);
  assert.deepEqual(rustHubRust, rustHubTs);
  // 멤버십과 정책은 허브마다 따로 만들었다.
  const sent = (s: Answer): string[] => s.oids.filter((o: string) => !/^(membership|policy)_/.test(o));
  assert.deepEqual(sent(rustHubTs), sent(tsHubTs));
  assert.equal(rustHubTs.treeHash, tsHubTs.treeHash);
});

test("redaction 이 허브를 거쳐 적용된다", async () => {
  const { repo, at } = await seed();
  const repoDir = dir();
  await admit(await Repo.init(repoDir), "admin");
  const hub = await startHub({ repoDir, port: 0, gated: true, auth: { required: true } });
  try {
    const early = dir();
    await rust("push", at, hub.url, signWith);
    await rust("pull", early, hub.url, { roots: [root.publicKey] });
    const op = (await repo.store.collect("operation")).find((o: any) => o.body.path === "f0.txt") as any;
    await repo.redact(op.body.blobOid, "r", actor.id, signWith);
    const pushed = await rust("push", at, hub.url, signWith);
    assert.equal(pushed.pushed, 1, JSON.stringify(pushed));
    const late = dir();
    for (const d of [early, late]) {
      const pulled = await rust("pull", d, hub.url, { roots: [root.publicKey] });
      assert.equal(pulled.applied, 1, JSON.stringify(pulled));
      assert.equal(((await (await Repo.open(d)).store.get(op.body.blobOid)) as any).redacted, true);
    }
  } finally {
    await hub.close();
  }
});
