// 키가 없는 기기에서 저절로 만드는 키와, 대화에 적는 번호. 참조 구현에는 없다.
import { test, after } from "node:test";
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { createHash, createPublicKey } from "node:crypto";
import { existsSync } from "node:fs";
import { mkdir, mkdtemp, readFile, readdir, realpath, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { Repo } from "../../reference/src/api/repo.ts";
import { verifyMessage } from "../../reference/src/core/identity.ts";
import type { Operation } from "../../reference/src/objects/types.ts";

const RUST = process.env.AVCS_BIN ?? fileURLToPath(new URL("../../target/debug/avcs", import.meta.url));
const scratch = await realpath(await mkdtemp(join(tmpdir(), "avcs-cross-auto-")));
after(() => rm(scratch, { recursive: true, force: true }));
let made = 0;
const fresh = (): string => join(scratch, String(made++));

type Env = Record<string, string>;
type Ran = { out: string; err: string; code: number | null };
const envOf = (home: string, more: Env = {}): NodeJS.ProcessEnv => ({
  ...process.env, AVCS_CONFIG_HOME: home, AVCS_AUTO_KEY: "", AVCS_ACTOR: "", AVCS_AUTHOR: "", CLAUDE_CODE_SESSION_ID: "",
  GIT_CONFIG_GLOBAL: "/dev/null", GIT_CONFIG_NOSYSTEM: "1", GIT_AUTHOR_NAME: "t", GIT_AUTHOR_EMAIL: "t@example.com",
  GIT_COMMITTER_NAME: "t", GIT_COMMITTER_EMAIL: "t@example.com", ...more,
});
const run = (bin: string, args: string[], cwd: string, home: string, more?: Env): Ran => {
  const r = spawnSync(bin, args, { cwd, env: envOf(home, more), encoding: "utf8" });
  return { out: r.stdout, err: r.stderr, code: r.status };
};
const avcs = (args: string[], cwd: string, home: string, more?: Env): Ran => run(RUST, args, cwd, home, more);
const ok = (ran: Ran): Ran => {
  assert.equal(ran.code, 0, ran.err);
  return ran;
};
const keysOf = (home: string): Promise<string[]> => readdir(join(home, "private")).then((all) => all.sort(), () => []);
const operations = async (dir: string): Promise<Operation[]> => (await Repo.open(dir)).store.collect<Operation>("operation");
/** 저장소 하나와, 고친 파일 하나. */
async function sample(home: string, git = false): Promise<string> {
  const dir = fresh();
  await mkdir(dir);
  if (git) ok(run("git", ["init", "-q", "-b", "main"], dir, home));
  ok(avcs(["init"], dir, home));
  await writeFile(join(dir, "a.txt"), "1\n");
  return dir;
}
/** 최상위 키를 믿게 하고 `ids` 를 멤버로 들인다. */
function govern(dir: string, home: string, ids: string[]): string {
  const root = fresh();
  ok(avcs(["root", "new", root], dir, home));
  ok(avcs(["root", "add", `${root}.pub`], dir, home));
  for (const id of ids) ok(avcs(["member", "add", id, "--role", "proposer", "--root-key", root], dir, home));
  return root;
}
const provision = (home: string, dir: string, ...ids: string[]): void => ids.forEach((id) => void ok(avcs(["key", "provision", id], dir, home)));

const MADE = /this computer had no signing key, so one was made: (agent:[0-9a-f]{8}) /;
const UNSIGNED = /not signed, and will be left out when it is pushed later\n.*avcs config actor/;

test("키가 없으면 만들고 한 번만 알리며, 그 키로 서명한다", async () => {
  const home = fresh();
  const dir = await sample(home);
  const first = ok(avcs(["commit", "-m", "m"], dir, home));
  const id = MADE.exec(first.err)![1]!;
  assert.match(first.err, /this computer signs with it/);
  assert.deepEqual(await keysOf(home), [`${id}.json`]);

  const key = JSON.parse(await readFile(join(home, "private", `${id}.json`), "utf8"));
  assert.deepEqual([key.actorId, key.actorKind, key.auto], [id, "ai_agent", true]);
  const publicKey = createPublicKey(key.privateKey);
  const der = publicKey.export({ type: "spki", format: "der" });
  assert.equal(id, `agent:${createHash("sha256").update(der).digest("hex").slice(0, 8)}`);

  const [op] = await operations(dir);
  assert.deepEqual([op!.actor.id, op!.actor.kind], [id, "ai_agent"]);
  assert.ok(verifyMessage(publicKey.export({ type: "spki", format: "pem" }).toString(), op!.oid!, op!.sig!.sig));

  // 다음부터는 말하지 않는다. 다른 저장소에서도 같은 키다.
  await writeFile(join(dir, "a.txt"), "2\n");
  assert.equal(ok(avcs(["commit", "-m", "m"], dir, home)).err, "");
  const other = await sample(home);
  assert.equal(ok(avcs(["commit", "-m", "m"], other, home)).err, "");
  assert.deepEqual((await operations(other)).map((o) => o.actor.id), [id]);
  assert.ok(existsSync(join(other, ".avcs", "keys", `${id}.json`)));
  // 사람의 키가 더 생겨도 저절로 만든 키로 쓴다. 승인처럼 사람이 할 일은 누구인지 묻는다.
  provision(home, other, "human:h");
  await writeFile(join(other, "a.txt"), "2\n");
  assert.equal(ok(avcs(["commit", "-m", "m"], other, home)).err, "");
  assert.ok((await operations(other)).every((o) => o.actor.id === id));
  govern(other, home, [id]);
  const point = /checkpoint_[0-9a-f]+/.exec(ok(avcs(["checkpoint"], other, home)).out)![0];
  assert.match(avcs(["approve", point, "--replaces", "none"], other, home).err, /no actor identity to approve as/);
});

test("읽기 명령은 키를 만들지 않는다", async () => {
  const home = fresh();
  const dir = await sample(home);
  for (const args of [["status"], ["log"], ["conflicts"], ["key", "ls"], ["config"], ["materialize"]]) avcs(args, dir, home);
  assert.ok(!existsSync(home));
});

test("여럿이 동시에 시작해도 키는 하나만 생긴다", async () => {
  const home = fresh();
  const dirs = await Promise.all(Array.from({ length: 8 }, () => sample(home)));
  const all = await Promise.all(dirs.map((cwd) => new Promise<string>((done, fail) => {
    const child = spawn(RUST, ["commit", "-m", "m"], { cwd, env: envOf(home), stdio: ["ignore", "ignore", "pipe"] });
    let err = "";
    child.stderr.on("data", (part) => (err += part));
    child.on("close", (code) => (code === 0 ? done(err) : fail(new Error(err))));
  })));
  assert.equal(all.filter((err) => MADE.test(err)).length, 1);
  const [file, ...more] = await keysOf(home);
  assert.deepEqual(more, []);
  for (const dir of dirs) assert.deepEqual((await operations(dir)).map((o) => `${o.actor.id}.json`), [file]);
});

test("끄면 만들지 않는다", async () => {
  const home = fresh();
  const dir = await sample(home);
  assert.equal(avcs(["config", "auto-key", "no"], dir, home).code, 1);
  ok(avcs(["config", "auto-key", "off"], dir, home));
  assert.match(ok(avcs(["config"], dir, home)).out, /autoKey = off/);
  ok(avcs(["commit", "-m", "m"], dir, home));
  assert.ok(!existsSync(home));
  assert.deepEqual((await operations(dir)).map((o) => [o.actor.id, o.sig]), [["human:cli", undefined]]);
  // 이미 만든 키는 꺼도 쓴다.
  ok(avcs(["commit", "-m", "m"], await sample(home), home));
  const off = await sample(home);
  ok(avcs(["config", "auto-key", "off"], off, home));
  ok(avcs(["commit", "-m", "m"], off, home));
  assert.match((await operations(off))[0]!.actor.id, /^agent:/);
});

test("키를 못 고르면 멤버가 없을 때만 쓰고, 쓸 때마다 알린다", async () => {
  const home = fresh();
  const dir = await sample(home);
  provision(home, dir, "human:h", "ai:a");
  for (const text of ["1\n", "2\n"]) {
    await writeFile(join(dir, "a.txt"), text);
    assert.match(ok(avcs(["commit", "-m", "m"], dir, home)).err, UNSIGNED);
  }
  assert.equal(ok(avcs(["commit", "-m", "m"], dir, home)).err, "");
  assert.deepEqual((await operations(dir)).map((o) => [o.actor.id, o.sig]), [["human:cli", undefined], ["human:cli", undefined]]);

  govern(dir, home, ["ai:a"]);
  const { store } = await Repo.open(dir);
  const before = await store.listOids();
  await writeFile(join(dir, "a.txt"), "3\n");
  for (const args of [["commit", "-m", "m"], ["git-sync", "-m", "m"]]) {
    const refused = avcs(args, dir, home);
    assert.equal(refused.code, 1);
    assert.match(refused.err, /nothing was committed: this repo has members, .*2 signing keys.*\n.*avcs config actor <id>.*ai:a, human:h/);
  }
  assert.deepEqual(await store.listOids(), before);
  assert.equal((await keysOf(home)).length, 2);
  ok(avcs(["commit", "-m", "m"], dir, home, { AVCS_ACTOR: "ai:a" }));
});

test("git 훅은 서명할 수 없어도 git 커밋을 막지 않는다", { skip: process.platform === "win32" }, async () => {
  const commit = (dir: string, home: string): Ran => {
    ok(run("git", ["add", "a.txt"], dir, home));
    return ok(run("git", ["commit", "-m", "m"], dir, home));
  };
  // 키가 없으면 만든다.
  const home = fresh();
  const dir = await sample(home, true);
  const err = commit(dir, home).err;
  assert.match(err, MADE);
  assert.doesNotMatch(err, /agent wrote|by an agent/);
  await writeFile(join(dir, "a.txt"), "2\n");
  assert.doesNotMatch(commit(dir, home).err, MADE);
  // 만든 키가 멤버가 아니면 쓰지 못한다.
  provision(home, dir, "ai:a");
  govern(dir, home, ["ai:a"]);
  const count = (await operations(dir)).length;
  await writeFile(join(dir, "a.txt"), "3\n");
  assert.match(commit(dir, home).err, /wrote nothing to AVCS, and git proceeds/);
  assert.equal((await operations(dir)).length, count);

  // 못 고를 때: 멤버가 없으면 알리고 쓰고, 있으면 쓰지 못했다고 알린다.
  const many = fresh();
  const at = await sample(many, true);
  provision(many, at, "human:h", "ai:a");
  assert.match(commit(at, many).err, UNSIGNED);
  govern(at, many, ["ai:a"]);
  await writeFile(join(at, "a.txt"), "2\n");
  const told = commit(at, many).err;
  assert.match(told, /wrote nothing to AVCS, and git proceeds.*this repo has members/);
  assert.equal((await operations(at)).length, 1);
  assert.doesNotMatch(run("git", ["log", "-1", "--format=%B"], at, many).out, /AVCS-Checkpoint/);
});

type Json = any;
/** 서버에 차례로 묻고 답을 모은다. */
async function ask(dir: string, home: string, calls: { name: string; arguments: Json; _meta?: Json }[], more: Env = {}, client = "codex"): Promise<Json[]> {
  const child = spawn(RUST, ["mcp"], { cwd: dir, env: envOf(home, { AVCS_MCP_WATCH_MS: "0", ...more }), stdio: ["pipe", "pipe", "ignore"] });
  const requests = [
    { method: "initialize", params: { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: client, version: "0" } } },
    ...calls.map((params) => ({ method: "tools/call", params })),
  ];
  child.stdin.end(requests.map((r, id) => `${JSON.stringify({ jsonrpc: "2.0", id, ...r })}\n`).join(""));
  let out = "";
  for await (const part of child.stdout.setEncoding("utf8")) out += part;
  return out.trim().split("\n").map((line) => JSON.parse(line)).slice(1).map((answer) => {
    const value = JSON.parse(answer.result.content[0].text);
    return answer.result.isError ? { error: value.error } : value;
  });
}

test("MCP 는 저절로 만든 키의 `agent:` 이름으로만 서명한다", async () => {
  const home = fresh();
  const dir = await sample(home);
  const id = MADE.exec(ok(avcs(["commit", "-m", "m"], dir, home)).err)![1]!;
  const path = join(home, "private", `${id}.json`);
  const key = JSON.parse(await readFile(path, "utf8"));
  const wrong = `agent:${id.endsWith("0") ? "1" : "0"}${"0".repeat(7)}`;
  await writeFile(join(home, "private", `${wrong}.json`), JSON.stringify({ ...key, actorId: wrong }));
  provision(home, dir, "agent:bob");
  govern(dir, home, [id, wrong, "agent:bob"]);
  const [intentOid] = await ask(dir, home, [{ name: "avcs.intent.create", arguments: { title: "t", owner: "human:h" } }]);
  const propose = async (by: string): Promise<Json> =>
    (await ask(dir, home, [{ name: "avcs.operation.propose", arguments: { intentOid, sessionOid: "", actor: { id: by }, path: "b.txt", content: "b\n", declaredPurpose: "p" } }]))[0];
  for (const by of ["agent:bob", wrong]) assert.match((await propose(by)).error, /is a person or does not say otherwise/, by);
  // 같은 키가 다른 이름의 멤버이기도 하면 그 이름은 사람일 수 있다.
  assert.match((await propose(id)).error, /is also that of agent:/);

  const clean = await sample(home);
  await rm(join(home, "private", `${wrong}.json`));
  govern(clean, home, [id]);
  const put = async (): Promise<Json> => (await ask(clean, home, [{ name: "avcs.operation.propose", arguments: { intentOid: "", sessionOid: "", actor: { id }, path: "b.txt", content: "b\n", declaredPurpose: "p" } }]))[0];
  const oid = await put();
  const op = (await operations(clean)).find((o) => o.oid === oid)!;
  assert.deepEqual([op.actor.id, op.sig?.keyId], [id, id]);
  // 저절로 만들었다는 표시가 없으면 거절한다.
  await writeFile(path, JSON.stringify({ ...key, auto: undefined }));
  assert.match((await put()).error, /is a person or does not say otherwise/);
});

test("세션에 대화 번호를 적고, 도구의 인자로 온 번호는 쓰지 않는다", async () => {
  const home = fresh();
  const dir = await sample(home);
  const start = { name: "avcs.session.start", arguments: { intentOid: "", actor: { id: "ai:a" }, threadId: "x", conversation: { id: "x", tool: "x", source: "call" }, _meta: { threadId: "x" } } };
  const claude = { CLAUDE_CODE_SESSION_ID: "p-1" };
  const { store } = await Repo.open(dir);
  const found = async (calls: Json[], more?: Env, client?: string): Promise<Json[]> => {
    const oids = await ask(dir, home, calls, more, client);
    return Promise.all(oids.map(async (oid) => (await store.get(oid) as Json).conversation));
  };
  assert.deepEqual(await found([{ ...start, _meta: { threadId: "t-1" } }, start], claude), [
    { id: "t-1", tool: "codex", source: "call" }, { id: "p-1", tool: "claude-code", source: "process" },
  ]);
  const [one, two] = await found([start, start]);
  assert.match(one.id, /^[0-9a-f]{32}$/);
  assert.deepEqual([one.tool, one.source, two], ["codex", "made", one]);
  const [other] = await found([start]);
  assert.notEqual(other.id, one.id);
});
