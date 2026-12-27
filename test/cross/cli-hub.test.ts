// TS ↔ Rust CLI 비교 — 허브와 주고받는 명령은 출력, 종료 코드, 남는 저장소가 같아야 한다.
//
// 다른 곳은 crates/README.md 의 「CLI」 표에 적는다.
import { after, test } from "node:test";
import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { existsSync } from "node:fs";
import { cp, mkdir, mkdtemp, readFile, realpath, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { Repo } from "../../src/api/repo.ts";
import { generateKeypair } from "../../src/core/identity.ts";
import { startHub } from "../../src/hub/hubServer.ts";
import type { Actor } from "../../src/objects/types.ts";

const RUST = process.env.AVCS_BIN ?? fileURLToPath(new URL("../../target/debug/avcs", import.meta.url));
const TS = fileURLToPath(new URL("../../src/cli.ts", import.meta.url));

const scratch = await realpath(await mkdtemp(join(tmpdir(), "avcs-cross-cli-hub-")));
after(() => rm(scratch, { recursive: true, force: true }));
let made = 0;
const fresh = (): string => join(scratch, String(made++));

type Ran = { out: string; err: string; code: number };
/** 허브가 이 프로세스에 있으므로 기다리는 동안 멈추지 않는다. */
const run = (bin: string, args: string[], cwd: string, more: Record<string, string> = {}): Promise<Ran> => {
  const env = { ...process.env, AVCS_CONFIG_HOME: join(scratch, "home"), NODE_NO_WARNINGS: "1", ...more };
  return new Promise((done) => {
    execFile(bin, args, { cwd, env, encoding: "utf8" }, (e, out, err) => done({ out, err, code: e ? Number(e.code) : 0 }));
  });
};
const ts = (args: string[], cwd: string, more?: Record<string, string>): Promise<Ran> =>
  run(process.execPath, ["--experimental-strip-types", TS, ...args], cwd, more);
const rust = (args: string[], cwd: string, more?: Record<string, string>): Promise<Ran> => run(RUST, args, cwd, more);

const actor: Actor = { kind: "human", id: "human:a" };
async function seed(): Promise<{ dir: string; repo: Repo }> {
  const dir = fresh();
  await mkdir(dir);
  const repo = await Repo.init(dir);
  const intentOid = await repo.createIntent({ title: "one", owner: actor.id });
  const sessionOid = await repo.startSession({ intentOid, actor });
  const by = { sessionOid, intentOid, actor, declaredPurpose: "p" };
  for (const path of ["a.txt", "b/한글.txt"]) await repo.proposeFileWrite({ ...by, path, content: `${path}\n` });
  await repo.proposeFileWrite({ ...by, path: "ws.txt", content: "ws\n", workspace: "w" });
  await repo.landWorkspace("w");
  return { dir, repo };
}

/** 두 구현에 저장소의 사본과 허브를 하나씩 주고 같은 명령을 돌려 답을 견준다. */
async function pair(dir: string) {
  const sides = await Promise.all([rust, ts].map(async (cli) => {
    const [at, home, hubDir] = [fresh(), fresh(), fresh()];
    await cp(dir, at, { recursive: true });
    await Repo.init(hubDir);
    return { cli, at, home, hub: await startHub({ repoDir: hubDir, port: 0, gated: false }) };
  }));
  const same = async (args: string[], sub = ""): Promise<Ran> => {
    const [r, t] = await Promise.all(sides.map(async ({ cli, at, home, hub }) => {
      const fill = (s: string): string => s.replaceAll("<hub>", hub.url).replaceAll("<repo>", at);
      const text = (s: string): string => s.replaceAll(hub.url, "<hub>").replaceAll(at, "<repo>");
      const ran = await cli(args.map(fill), join(at, sub), { AVCS_CONFIG_HOME: home });
      return { out: text(ran.out), err: text(ran.err), code: ran.code };
    }));
    assert.deepEqual(r, t, args.join(" "));
    return r!;
  };
  const close = (): Promise<unknown> => Promise.all(sides.map(({ hub }) => hub.close()));
  return { same, close, sides };
}

async function state(at: string): Promise<unknown> {
  const repo = await Repo.open(at);
  const oids = (await repo.store.listOids()).filter((oid) => !oid.startsWith("view_")).sort();
  return { oids, landed: await repo.landedWorkspaces(), tree: (await repo.materialize("main")).treeHash };
}

test("remote 는 두 구현이 같은 설정을 쓴다", async () => {
  const { same, close, sides } = await pair((await seed()).dir);
  try {
    await same(["remote"]);
    assert.equal((await same(["remote", "add", "origin", "<hub>/"])).out, "remote origin → <hub>/\n");
    await same(["remote", "add", "far", "https://h/a", "--auto-sync", "--freshness-ms", "500"]);
    await same(["remote", "ls"]);
    const kept = await Promise.all(sides.map(async ({ at, hub }) => JSON.parse((await readFile(join(at, ".avcs/remotes.json"), "utf8")).replaceAll(hub.url, "<hub>"))));
    assert.deepEqual(kept[0], kept[1]);
    await same(["remote", "rm", "far"]);
    await same(["remote", "rm", "far"]);
    await same(["remote"]);
    for (const args of [["remote", "add", "x"], ["remote", "add", "x", "ftp://h"], ["remote", "rm"], ["remote", "what"], ["sync", "nowhere"], ["pull"], ["push"], ["push", "x"], ["clone"]]) {
      assert.equal((await same(args)).code, 1, args.join(" "));
    }
  } finally {
    await close();
  }
});

test("push·sync·clone·pull 은 두 구현이 같은 것을 보내고 받는다", async () => {
  const { same, close, sides } = await pair((await seed()).dir);
  try {
    assert.match((await same(["push", "<hub>"])).out, /^pushed \d+ object\(s\) to <hub>\n$/);
    await same(["push", "<hub>"]);
    assert.match((await same(["clone", "<hub>", "copy"])).out, /into copy, wrote 3 file\(s\) {2}\[remote origin recorded\]\n$/);
    for (const { at } of sides) assert.equal(await readFile(join(at, "copy/b/한글.txt"), "utf8"), "b/한글.txt\n");
    for (const { cli, at, home } of sides) {
      await writeFile(join(at, "copy/new.txt"), "new\n");
      const done = await cli(["commit", "-m", "m", "--author", actor.id], join(at, "copy"), { AVCS_CONFIG_HOME: home });
      assert.equal(done.code, 0, done.err);
    }
    assert.match((await same(["sync"], "copy")).out, /^synced with origin: pulled 0, pushed \d+\n$/);
    assert.match((await same(["pull", "<hub>"])).out, /^pulled \d+ object\(s\) from hub <hub>\n$/);
    for (const { at } of sides) {
      assert.deepEqual(await state(at), await state(join(at, "copy")));
      assert.match(JSON.parse(await readFile(join(at, "copy/.avcs/last-sync.json"), "utf8")).origin, /^\d{4}-.*Z$/);
    }
    // 다른 저장소에서 바로 받는다.
    for (const { at } of sides) await Repo.init(join(at, "third"));
    assert.match((await same(["pull", ".."], "third")).out, /^pulled \d+ object\(s\)\n$/);
    await same(["pull", ".."], "third");
  } finally {
    await close();
  }
});

test("비공개 작업과 그 내용은 저장소를 떠나지 않는다", async () => {
  const { dir, repo } = await seed();
  const intentOid = await repo.createIntent({ title: "mine", owner: actor.id });
  const sessionOid = await repo.startSession({ intentOid, actor });
  const blobOid = await repo.putBlob("mine only\n");
  const op = await repo.proposeOperation({
    sessionOid, intentOid, actor, target: { entityKind: "file", entityId: "mine.txt" },
    body: { kind: "put_file", path: "mine.txt", blobOid }, declaredPurpose: "p", private: true,
  });
  const hubDir = fresh();
  await Repo.init(hubDir);
  const hub = await startHub({ repoDir: hubDir, port: 0, gated: false });
  try {
    const pushed = await rust(["push", hub.url], dir);
    assert.equal(pushed.code, 0, pushed.err);
    const third = fresh();
    await Repo.init(third);
    assert.equal((await rust(["pull", dir], third)).code, 0);
    for (const at of [hubDir, third]) {
      const oids = await (await Repo.open(at)).store.listOids();
      for (const oid of [op, blobOid]) assert.ok(!oids.includes(oid), oid);
    }
  } finally {
    await hub.close();
  }
});

test("멤버가 있는 허브는 키로 서명해 받고, root 키가 있어야 파일을 쓴다", async () => {
  const root = { keyId: "root", ...generateKeypair() };
  const { dir, repo } = await seed();
  const home = fresh();
  assert.equal((await rust(["key", "provision", actor.id], dir, { AVCS_CONFIG_HOME: home })).code, 0);
  const publicKey = (await rust(["key", "show", actor.id], dir, { AVCS_CONFIG_HOME: home })).out;
  const hubDir = fresh();
  for (const to of [repo, await Repo.init(hubDir)]) await to.registerMembership({ actorId: actor.id, publicKey, role: "admin", actorKind: "human", root });
  const hub = await startHub({ repoDir: hubDir, port: 0, gated: false, auth: { required: true } });
  try {
    const rootFile = join(scratch, "root.pub");
    await writeFile(rootFile, root.publicKey);
    const env = { AVCS_CONFIG_HOME: home };
    assert.equal((await rust(["root", "add", rootFile], dir, env)).code, 0);
    const unsigned = await rust(["push", hub.url], dir, { AVCS_CONFIG_HOME: fresh() });
    assert.equal(unsigned.code, 1);
    const pushed = await rust(["push", hub.url], dir, env);
    assert.equal(pushed.code, 0, pushed.err);

    const copy = fresh();
    const cloned = await rust(["clone", hub.url, copy], scratch, env);
    assert.equal(cloned.code, 1);
    assert.match(cloned.err, /add the root key/);
    assert.match(cloned.out, /wrote 0 file\(s\).*\[signing as human:a\]/);
    assert.ok(!existsSync(join(copy, "a.txt")));
    assert.equal((await rust(["root", "add", rootFile], copy, env)).code, 0);
    assert.equal((await rust(["sync"], copy, env)).code, 0);
  } finally {
    await hub.close();
  }
});

/** 두 구현이 따로 만든 오브젝트의 이름과 시각만 다르다. */
const plainly = ({ out, err, code }: Ran): Ran => {
  const same = (s: string): string => s.replace(/(checkpoint|operation)_[0-9a-f]+/g, "$1_…").replace(/^avcs: .*\n/gm, "");
  return { out: same(out), err: same(err), code };
};

test("land 와 submit 은 두 구현이 같은 답을 내고 같은 파일을 head 로 만든다", async () => {
  const { close, sides } = await pair((await seed()).dir);
  const both = async (args: string[], sub = ""): Promise<Ran> => {
    const [r, t] = await Promise.all(sides.map(async ({ cli, at, home, hub }) => {
      const ran = await cli(args, join(at, sub), { AVCS_CONFIG_HOME: home, AVCS_ACTOR: "" });
      return plainly({ ...ran, out: ran.out.replaceAll(hub.url, "<hub>"), err: ran.err.replaceAll(hub.url, "<hub>") });
    }));
    assert.deepEqual(r, t, args.join(" "));
    return r!;
  };
  const heads = async (sub: string): Promise<void> => {
    const trees = await Promise.all(sides.map(async ({ at }) => {
      const repo = await Repo.open(join(at, sub));
      const head = await repo.protectedHead("main");
      return head ? (await repo.store.get(head) as unknown as { treeHash: string }).treeHash : null;
    }));
    assert.ok(trees[0]);
    assert.equal(trees[0], trees[1]);
  };
  try {
    // 허브가 없으면 여기서 head 를 만든다.
    assert.equal((await both(["land"])).code, 1);
    assert.match((await both(["land", "--as", actor.id])).out, /^✓ landed — head is now checkpoint_….* \(1 attempt\(s\), via local\)\n$/);
    await heads("");
    assert.equal((await both(["submit", "--as", actor.id])).code, 1);

    for (const { cli, at, home, hub } of sides) {
      const env = { AVCS_CONFIG_HOME: home };
      for (const args of [["push", hub.url], ["clone", hub.url, "one"], ["clone", hub.url, "two"]]) assert.equal((await cli(args, at, env)).code, 0);
      for (const [name, by] of [["one", "human:a"], ["two", "human:b"]] as const) {
        await writeFile(join(at, name, "a.txt"), `${name}\n`);
        const done = await cli(["commit", "-m", name, "--author", by], join(at, name), env);
        assert.equal(done.code, 0, done.err);
      }
    }
    assert.match((await both(["land", "--as", "human:a", "-m", "first"], "one")).out, /via hub\)\n$/);
    assert.match((await both(["submit", "--as", "human:a"], "one")).out, /^✓ advanced/);
    // 다른 쪽이 같은 줄을 고쳤으니 사람이 정해야 한다.
    const refused = await both(["submit", "--as", "human:b"], "two");
    assert.equal(refused.code, 1);
    assert.match(refused.err, /^✗ conflict — 1 key\(s\)/);
    const open = await both(["land", "--as", "human:b"], "two");
    assert.equal(open.code, 1);
    assert.match(open.err, /^✗ not landed \(conflict\) after 1 attempt/);
    for (const { hub } of sides) assert.equal(await fetch(`${hub.url}/version`).then((r) => r.ok), true);
  } finally {
    await close();
  }
});
