// 키가 없는 기기에서 저절로 만드는 키와, 대화에 적는 번호. 참조 구현에는 없다.
import { test, after } from "node:test";
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { createHash, createPublicKey } from "node:crypto";
import { existsSync } from "node:fs";
import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { chmod, mkdir, mkdtemp, readFile, readdir, realpath, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { Repo } from "../../reference/src/api/repo.ts";
import { verifyMessage } from "../../reference/src/core/identity.ts";
import { startHub } from "../../reference/src/hub/hubServer.ts";
import type { Actor, Operation } from "../../reference/src/objects/types.ts";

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

/** `n.txt` 를 서로 다르게 새로 만든 두 작업. */
async function disagree(dir: string): Promise<void> {
  const repo = await Repo.open(dir);
  const intentOid = await repo.createIntent({ title: "t", owner: "human:h" });
  for (const id of ["ai:a", "ai:b"]) {
    const actor: Actor = { kind: "ai_agent", id };
    const sessionOid = await repo.startSession({ intentOid, actor });
    await repo.proposeOperation({
      sessionOid, intentOid, actor, target: { entityKind: "file", entityId: "n.txt" }, declaredPurpose: id, causalDeps: [],
      body: { kind: "put_file", path: "n.txt", blobOid: await repo.putBlob(`${id}\n`) },
    });
  }
}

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

test("사람이 할 일은 저절로 만든 키가 하나뿐이어도 누구인지 묻는다", async () => {
  const home = fresh();
  const dir = await sample(home);
  const id = MADE.exec(ok(avcs(["commit", "-m", "m"], dir, home)).err)![1]!;
  const { store } = await Repo.open(dir);
  /** 이름을 말하지 않으면 묻고 멈추며, 말하면 묻지 않는다. */
  const asks = async (args: string[], why: RegExp): Promise<void> => {
    const before = await store.listOids();
    const asked = avcs(args, dir, home);
    assert.equal(asked.code, 1, args.join(" "));
    assert.match(asked.err, why);
    assert.deepEqual(await store.listOids(), before);
    ok(avcs(["config", "actor", id], dir, home));
    const set = avcs(args, dir, home);
    ok(avcs(["config", "actor", "--unset"], dir, home));
    for (const named of [set, avcs([...args, "--as", id], dir, home), avcs(args, dir, home, { AVCS_ACTOR: id })]) assert.doesNotMatch(named.err, /no actor identity/);
  };
  await disagree(dir);
  const listed = ok(avcs(["conflicts"], dir, home)).out;
  const conflict = /conflict_[0-9a-f]+/.exec(listed)?.[0];
  assert.ok(conflict, listed);
  await asks(["decide", conflict, "--choose", "1"], /no actor identity to decide as/);
  // 멤버이고 역할이 있어도 묻는다.
  const root = govern(dir, home, []);
  ok(avcs(["member", "add", id, "--role", "admin", "--root-key", root], dir, home));
  const point = /checkpoint_[0-9a-f]+/.exec(ok(avcs(["checkpoint"], dir, home)).out)![0];
  await asks(["approve", point, "--replaces", "none"], /no actor identity to approve as/);
  await asks(["protection", "set", "--approvals", "1"], /no actor identity to sign as/);
  // 사람의 키가 하나뿐이면 전처럼 그 키를 쓴다.
  const person = fresh();
  const other = await sample(person);
  provision(person, other, "human:h");
  assert.doesNotMatch(avcs(["protection", "set", "--approvals", "1"], other, person).err, /no actor identity/);
});

test("토큰이 있으면 저절로 만든 키로는 읽지 않는다", async () => {
  const [home, hubDir] = [fresh(), fresh()];
  const dir = await sample(home);
  await Repo.init(hubDir);
  const hub = await startHub({ repoDir: hubDir, port: 0, gated: false });
  let seen: { does: string; how: string }[] = [];
  let takesTokens = true;
  const between = createServer(async (request, response) => {
    const parts: Buffer[] = [];
    for await (const part of request) parts.push(part as Buffer);
    const reads = request.method === "GET" || request.url!.endsWith("/objects/fetch");
    seen.push({ does: reads ? "read" : "write", how: (request.headers.authorization ?? "none").split(" ")[0]! });
    if (!takesTokens && request.headers.authorization?.startsWith("Bearer ")) return void response.writeHead(401, { "content-type": "application/json" }).end("{}");
    const answer = await fetch(new URL(request.url!, hub.url), { method: request.method!, headers: { "content-type": "application/json" }, ...(parts.length > 0 && { body: Buffer.concat(parts) }) });
    response.writeHead(answer.status, { "content-type": "application/json" }).end(Buffer.from(await answer.arrayBuffer()));
  });
  await new Promise<void>((done) => between.listen(0, "127.0.0.1", done));
  const url = `http://127.0.0.1:${(between.address() as AddressInfo).port}`;
  /** 요청마다 읽는지 쓰는지와, 무엇으로 자기를 밝혔는지. */
  const how = async (args: string[], more: Env, at = dir, keys = home): Promise<string[]> => {
    seen = [];
    const child = spawn(RUST, args, { cwd: at, env: envOf(keys, more), stdio: ["ignore", "pipe", "pipe"] });
    let said = "";
    for (const stream of [child.stdout, child.stderr]) stream.on("data", (part) => (said += part));
    assert.equal(await new Promise((done) => child.on("close", done)), 0, said);
    assert.doesNotMatch(said, /signing as/);
    return [...new Set(seen.map((s) => `${s.does} ${s.how}`))].sort();
  };
  try {
    const token = { AVCS_HUB_TOKEN: "t", AVCS_HUB_TOKEN_ORIGIN: url };
    assert.deepEqual(await how(["pull", url], token), ["read Bearer"]);
    ok(avcs(["commit", "-m", "m"], dir, home));
    assert.deepEqual(await how(["pull", url], token), ["read Bearer"]);
    assert.deepEqual(await how(["push", url], token), ["read Bearer", "write AVCS-Sig"]);
    assert.deepEqual(await how(["clone", url, fresh()], token), ["read Bearer"]);
    // 서버가 토큰을 받지 않으면 읽기도 그 키로 한 번 더 묻는다.
    takesTokens = false;
    assert.deepEqual(await how(["pull", url], token), ["read AVCS-Sig", "read Bearer"]);
    await writeFile(join(dir, "a.txt"), "2\n");
    ok(avcs(["commit", "-m", "m"], dir, home));
    assert.deepEqual(await how(["push", url], token), ["read AVCS-Sig", "read Bearer", "write AVCS-Sig"]);
    takesTokens = true;
    // 토큰이 없으면 그 키로, 저절로 만든 키가 아니면 토큰이 있어도 키로 읽는다.
    assert.deepEqual(await how(["pull", url], { AVCS_HUB_TOKEN: "" }), ["read AVCS-Sig"]);
    const person = fresh();
    const other = await sample(person);
    provision(person, other, "human:h");
    assert.deepEqual(await how(["pull", url], token, other, person), ["read AVCS-Sig"]);
  } finally {
    between.close();
    await hub.close();
  }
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
  // on 도 off 도 아니면 만들지 않고, 그렇다고 알린다.
  for (const [value, told] of [["1", true], ["ON", true], ["off", false]] as const) {
    await writeFile(join(dir, "a.txt"), `${value}\n`);
    const { err } = ok(avcs(["commit", "-m", "m"], dir, home, { AVCS_AUTO_KEY: value }));
    assert.equal(err.includes(`AVCS_AUTO_KEY has to be on or off, not "${value}", so no signing key was made`), told, err);
    assert.ok(!existsSync(home));
  }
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
  const refused = commit(dir, home).err;
  assert.match(refused, /wrote nothing to AVCS, and git proceeds/);
  assert.match(refused, /`avcs key show agent:[0-9a-f]{8}` prints.*`avcs config actor <id>`/);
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

test("서명할 수 없어도 git 병합은 끝나고, 쓰지 못했다고 알린다", { skip: process.platform === "win32" }, async () => {
  const home = fresh();
  const dir = await sample(home, true);
  const git = (...args: string[]): Ran => ok(run("git", args, dir, home));
  git("add", "a.txt");
  git("commit", "-m", "m");
  // 훅이 없는 곳에서 만든 커밋을 가져온다.
  const far = fresh();
  git("clone", "-q", dir, far);
  await writeFile(join(far, "b.txt"), "b\n");
  for (const args of [["checkout", "-q", "-b", "topic"], ["add", "b.txt"], ["commit", "-q", "-m", "b"]]) ok(run("git", args, far, home));
  git("fetch", "-q", far, "topic:topic");
  provision(home, dir, "ai:a");
  govern(dir, home, ["ai:a"]);
  const count = (await operations(dir)).length;
  assert.match(git("merge", "--no-edit", "topic").err, /post-merge wrote nothing to AVCS, and git proceeds/);
  assert.equal(await readFile(join(dir, "b.txt"), "utf8"), "b\n");
  assert.equal((await operations(dir)).length, count);
});

const isRoot = process.getuid?.() === 0;
test("키를 읽을 권한이 없어도 git 커밋을 막지 않고, 열린 충돌은 막는다", { skip: process.platform === "win32" || isRoot }, async () => {
  const home = fresh();
  const dir = await sample(home, true);
  const id = MADE.exec(ok(avcs(["commit", "-m", "m"], dir, home)).err)![1]!;
  const count = (await operations(dir)).length;
  const closed = async (path: string, work: () => Promise<void>): Promise<void> => {
    const mode = path.endsWith(".json") ? 0o600 : 0o700;
    await chmod(path, 0);
    await work().finally(() => chmod(path, mode));
  };
  const places = [join(home, "private", `${id}.json`), join(home, "private"), home];
  for (const [n, path] of places.entries()) {
    await writeFile(join(dir, "a.txt"), `${n + 2}\n`);
    ok(run("git", ["add", "a.txt"], dir, home));
    await closed(path, async () => {
      assert.match(ok(run("git", ["commit", "-m", "m"], dir, home)).err, /wrote nothing to AVCS, and git proceeds[^]*Permission denied[^]*see to it that you can read them/, path);
      assert.equal(avcs(["commit", "-m", "m"], dir, home).code, 1);
    });
    assert.equal((await operations(dir)).length, count);
  }
  await disagree(dir);
  await writeFile(join(dir, "a.txt"), "9\n");
  ok(run("git", ["add", "a.txt"], dir, home));
  await closed(places[0]!, async () => {
    const stopped = run("git", ["commit", "-m", "m"], dir, home);
    assert.equal(stopped.code, 1);
    assert.match(stopped.err, /open conflict\(s\) — resolve/);
  });
});

type Json = any;
/** 서버에 차례로 묻고 답을 모은다. */
async function ask(...how: Parameters<typeof answers>): Promise<Json[]> {
  return (await answers(...how)).map((answer) => answer.value);
}
/** 답마다 값과, 함께 온 알림. */
async function answers(dir: string, home: string, calls: { name: string; arguments: Json; _meta?: Json }[], more: Env = {}, client = "codex"): Promise<{ value: Json; told: string }[]> {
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
    const told = answer.result.content.slice(1).flatMap((c: Json) => JSON.parse(c.text).warnings).join("\n");
    return { value: answer.result.isError ? { error: value.error } : value, told };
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

const call = (name: string, args: Json, threadId?: string): Json => ({ name, arguments: args, ...(threadId && { _meta: { threadId } }) });
const put = (args: Json): Json => call("avcs.operation.propose", { intentOid: "", sessionOid: "", path: "b.txt", content: "b\n", declaredPurpose: "p", ...args });

test("MCP 의 쓰는 도구도 키가 없으면 만들고, 멤버가 없는 저장소에서도 서명한다", async () => {
  const home = fresh();
  const dir = await sample(home);
  const { store } = await Repo.open(dir);
  const [first, again] = await answers(dir, home, [put({}), put({ path: "c.txt" })]);
  const id = MADE.exec(first!.told)![1]!;
  assert.deepEqual(await keysOf(home), [`${id}.json`]);
  assert.equal(again!.told, "");
  const signed = async (oid: string): Promise<Json> => {
    const { actor = undefined, producedBy = actor, sig } = await store.get(oid) as Json;
    if (sig) {
      const { privateKey } = JSON.parse(await readFile(join(home, "private", `${sig.keyId}.json`), "utf8"));
      const pem = createPublicKey(privateKey).export({ type: "spki", format: "pem" }).toString();
      assert.ok(verifyMessage(pem, oid, sig.sig));
    }
    return [producedBy.id, producedBy.name, sig?.keyId];
  };
  for (const { value } of [first!, again!]) assert.deepEqual(await signed(value), [id, undefined, id]);

  // 키가 없는 에이전트의 이름은 보여 주기만 한다.
  const [shown] = await answers(dir, home, [put({ actor: { id: "ai:a" } })]);
  assert.deepEqual(await signed(shown!.value), [id, "ai:a", id]);
  assert.match(shown!.told, new RegExp(`no local signing key for ai:a, so this is by ${id}`));
  const evidence = await ask(dir, home, [call("avcs.evidence.attach", { forOps: [shown!.value], kind: "unit_test", result: "pass", actor: { id: "ai:a" } })]);
  assert.deepEqual(await signed(evidence[0]), [id, "ai:a", id]);
  // 키가 있으면 그 이름으로 서명하고, 사람과 CI 는 키를 빌려 쓰지 않는다.
  provision(home, dir, "ai:a", "human:h");
  const rest = await answers(dir, home, [put({ actor: { id: "ai:a" } }), put({ actor: { id: "human:h", kind: "human" } }), put({ actor: { id: "human:h" } }), put({ actor: { id: "ci:x", kind: "ci_bot" } })]);
  assert.deepEqual(await Promise.all(rest.map((r) => signed(r.value))), [["ai:a", undefined, "ai:a"], ["human:h", undefined, undefined], ["human:h", undefined, undefined], ["ci:x", undefined, undefined]]);
  assert.equal(rest[0]!.told, "");
  for (const { told } of rest.slice(1)) assert.match(told, /is not signed, and will be left out when it is pushed later/);
  assert.equal((await keysOf(home)).length, 3);
});

test("MCP 는 사람의 키만 있는 기기에 키를 더 만들지 않고, 끄면 만들지 않는다", async () => {
  const home = fresh();
  const dir = await sample(home);
  const [off] = await answers(dir, home, [put({})], { AVCS_AUTO_KEY: "off" });
  assert.equal(off!.told, "");
  assert.ok(!existsSync(home));
  provision(home, dir, "human:h");
  const [asked] = await answers(dir, home, [put({})]);
  assert.match(asked!.told, /avcs key provision ai:<name>/);
  assert.deepEqual(await keysOf(home), ["human:h.json"]);
  assert.deepEqual((await operations(dir)).map((o) => o.sig), [undefined, undefined]);
});

test("옮긴 작업은 이 기기의 키로 서명한 것일 때만 같은 이름으로 서명한다", async () => {
  const home = fresh();
  const dir = await sample(home);
  await disagree(dir);
  provision(home, dir, "ai:a");
  const theirs = (await operations(dir)).find((o) => o.actor.id === "ai:a")!.oid!;
  const [mine, line] = await ask(dir, home, [put({ actor: { id: "ai:a" } }), call("avcs.line.create", { name: "rel" })]);
  assert.ok(!line.error, line.error);
  const port = (opOid: string, more = {}): Json => call("avcs.operation.backport", { sourceOpOid: opOid, targetLine: "rel", ...more });
  const [own, other, named] = await answers(dir, home, [port(mine), port(theirs), port(theirs, { actor: { id: "ai:a" } })]);
  const by = new Map((await operations(dir)).map((o) => [o.oid, [o.actor.id, o.sig?.keyId]]));
  assert.deepEqual([own, other, named].map((a) => by.get(a!.value)), [["ai:a", "ai:a"], ["ai:a", undefined], ["ai:a", "ai:a"]]);
  assert.match(other!.told, /name in `actor` the agent who does it/);
});

test("멤버가 있는 저장소에서 이름 없이 옮긴 작업은 쓴 이의 키가 이 기기에 있어야 서명한다", async () => {
  const [home, elsewhere] = [fresh(), fresh()];
  const dir = await sample(home);
  const id = MADE.exec(ok(avcs(["commit", "-m", "m"], dir, home)).err)![1]!;
  provision(elsewhere, dir, "ai:other");
  const root = govern(dir, home, [id]);
  const card = fresh();
  await writeFile(card, ok(avcs(["key", "show", "ai:other"], dir, elsewhere)).out);
  ok(avcs(["member", "add", "ai:other", "--role", "proposer", "--root-key", root, "--public-key", card], dir, home));
  ok(avcs(["root", "add", `${root}.pub`], dir, elsewhere));
  const [theirs] = await ask(dir, elsewhere, [put({ actor: { id: "ai:other" } })]);
  assert.equal(typeof theirs, "string", theirs.error);
  const [mine, line] = await ask(dir, home, [put({ path: "c.txt" }), call("avcs.line.create", { name: "rel" })]);
  assert.ok(!line.error, line.error);
  const { store } = await Repo.open(dir);
  const before = await store.listOids();
  const port = (opOid: string, more = {}): Json => call("avcs.operation.backport", { sourceOpOid: opOid, targetLine: "rel", ...more });
  const [bare] = await ask(dir, home, [port(theirs)]);
  assert.match(bare.error, /no local signing key for ai:other.*name in `actor` the agent/);
  assert.deepEqual(await store.listOids(), before);
  const done = await ask(dir, home, [port(theirs, { actor: { id: "ai:x" } }), port(mine)]);
  const by = new Map((await operations(dir)).map((o) => [o.oid, [o.actor.id, o.sig?.keyId]]));
  assert.deepEqual(done.map((oid) => by.get(oid)), [[id, id], [id, id]]);
});

test("같은 대화라도 이름을 다르게 준 에이전트의 예약과 작업은 남의 것이다", async () => {
  const home = fresh();
  const dir = await sample(home);
  const [a, b] = [{ actor: { id: "ai:a" } }, { actor: { id: "ai:b" } }];
  const [session] = await ask(dir, home, [call("avcs.session.start", { intentOid: "", ...a }, "t")]);
  // 세션을 비워도 같다.
  for (const [sessionOid, path] of [[session, "b.txt"], ["", "c.txt"]]) {
    const lease = (who: Json): Json => call("avcs.lease.request", { sessionOid, intentOid: "", writeScopes: [`file:${path}`], ...who }, "t");
    const [held, refused, again, unnamed] = await answers(dir, home, [lease(a), lease(b), lease(a), lease({})]);
    assert.deepEqual([held, refused, again, unnamed].map((r) => r!.value.granted), [true, false, true, true]);
    assert.equal(refused!.value.conflicts[0].otherName, "ai:a");
    assert.equal(refused!.value.conflicts[0].otherConversation, undefined);
    assert.match(refused!.told, /another agent on the same key, and not of this one/);
    assert.doesNotMatch(refused!.told, /ai:a/);

    const write = (who: Json, content: string): Json => put({ sessionOid, path, content, warnContention: true, ...who });
    const wrote = await ask(dir, home, [write(a, "1\n"), write(a, "2\n"), write({}, "3\n"), write(b, "4\n")]);
    const names = (warnings: Json[]): Json[] => warnings.flatMap((w) => w.theirs.map((t: Json) => t.otherName));
    assert.deepEqual(wrote.map((w) => names(w.contentionWarnings)), [[], [], [], ["ai:a", "ai:a"]]);

    const check = (more: Json): Json => call("avcs.contention.check", { keys: [`file:${path}`], ...more }, "t");
    const seen = await ask(dir, home, [check({ actor: "ai:a" }), check({ actor: "ai:b" })]);
    assert.deepEqual(seen.map(names), [["ai:b"], ["ai:a", "ai:a"]]);
    assert.deepEqual(seen.map((w) => w.flatMap((k: Json) => k.leaseHolders).length), [0, 2]);
  }
});

test("이름이 같아도 다른 대화의 예약과 작업은 남의 것이다", async () => {
  const home = fresh();
  const dir = await sample(home);
  const start = (thread: string): Json => call("avcs.session.start", { intentOid: "" }, thread);
  const [one, two, same] = await ask(dir, home, [start("t-1"), start("t-2"), start("t-1")]);
  const lease = (sessionOid: string): Json => call("avcs.lease.request", { sessionOid, intentOid: "", writeScopes: ["file:b.txt"] });
  const [held, refused, again] = await answers(dir, home, [lease(one), lease(two), lease(same)]);
  assert.equal(held!.value.granted, true);
  assert.equal(refused!.value.granted, false);
  assert.equal(refused!.value.conflicts[0].otherConversation, true);
  assert.match(refused!.told, /another conversation with the same name \(agent:/);
  assert.equal(again!.value.granted, true);

  const write = (sessionOid: string, content: string): Json => put({ sessionOid, content, warnContention: true });
  const [, theirs, mine, unknown] = await answers(dir, home, [write(one, "1\n"), write(two, "2\n"), write(same, "3\n"), write("", "4\n")]);
  const rivals = (a: Json): Json[] => a.value.contentionWarnings.flatMap((w: Json) => w.theirs);
  assert.deepEqual(rivals(theirs).map((r) => r.otherConversation), [true]);
  assert.match(theirs!.told, /another conversation with the same name/);
  assert.equal(rivals(mine).length, 1);
  assert.deepEqual(rivals(unknown), []);
  const id = (await operations(dir))[0]!.actor.id;
  const check = (thread: string): Json => call("avcs.contention.check", { keys: ["file:b.txt"], actor: id }, thread);
  const [seen, none] = await ask(dir, home, [check("t-3"), check("t-1")]);
  assert.equal(seen[0].leaseHolders.length, 2);
  assert.ok((none[0]?.leaseHolders ?? []).every((l: Json) => l.otherConversation));
});

test("commit 도 도구가 알려 준 대화 번호를 적고, 같은 이름의 다른 대화를 알린다", async () => {
  const home = fresh();
  const dir = await sample(home);
  const { store } = await Repo.open(dir);
  const commit = async (text: string, thread: string): Promise<string> => {
    await writeFile(join(dir, "a.txt"), text);
    return ok(avcs(["commit", "-m", "m"], dir, home, { CLAUDE_CODE_SESSION_ID: thread })).err;
  };
  await commit("1\n", "p-1");
  const [op] = await operations(dir);
  assert.deepEqual((await store.get(op!.sessionOid) as Json).conversation, { id: "p-1", tool: "claude-code", source: "process" });
  const session = (await ask(dir, home, [call("avcs.session.start", { intentOid: "" }, "p-1")]))[0];
  await ask(dir, home, [call("avcs.lease.request", { sessionOid: session, intentOid: "", writeScopes: ["file:a.txt"] })]);
  assert.doesNotMatch(await commit("2\n", "p-1"), /another conversation/);
  assert.doesNotMatch(await commit("3\n", ""), /another conversation/);
  assert.match(await commit("4\n", "p-2"), /another conversation with the same name \(agent:/);
});

test("키를 만들다 강제로 꺼져도 다음 commit 이 키를 만들고 서명한다", async () => {
  const home = fresh();
  const dir = await sample(home);
  const lock = join(home, "locks", "key.lock");
  await mkdir(lock, { recursive: true });
  await writeFile(join(lock, "owner"), `1:${Date.now()}:0`);
  const id = MADE.exec(ok(avcs(["commit", "-m", "m"], dir, home)).err)![1]!;
  assert.deepEqual((await operations(dir)).map((o) => [o.actor.id, o.sig?.keyId]), [[id, id]]);
});

test("멤버가 있는 저장소에서 쓰기가 거절돼도 키를 만들었으면 알린다", async () => {
  const [home, elsewhere] = [fresh(), fresh()];
  const dir = await sample(home);
  provision(elsewhere, dir, "ai:other");
  const root = govern(dir, elsewhere, ["ai:other"]);
  ok(avcs(["root", "add", `${root}.pub`], dir, home));
  assert.deepEqual(await keysOf(home), []);
  const [first, again] = await answers(dir, home, [put({}), put({})]);
  for (const { value } of [first!, again!]) assert.match(value.error, /nothing was written/);
  const id = MADE.exec(first!.told)![1]!;
  assert.deepEqual(await keysOf(home), [`${id}.json`]);
  assert.equal(again!.told, "");
  assert.deepEqual(await operations(dir), []);
});

test("키를 읽을 권한이 없으면 멤버가 없는 저장소에서만 알리고 서명 없이 쓴다", { skip: process.platform === "win32" || isRoot }, async () => {
  const home = fresh();
  const dir = await sample(home);
  const [mine, line] = await ask(dir, home, [put({}), call("avcs.line.create", { name: "rel" })]);
  assert.ok(!line.error, line.error);
  const id = (await operations(dir))[0]!.actor.id;
  const { store } = await Repo.open(dir);
  const actor = { id: "ai:a" };
  const calls = [
    put({ actor, path: "c.txt" }), put({ path: "d.txt" }),
    call("avcs.operation.backport", { sourceOpOid: mine, targetLine: "rel" }),
    call("avcs.evidence.attach", { forOps: [mine], kind: "lint", result: "pass", actor }),
    call("avcs.session.start", { intentOid: "", actor }),
    call("avcs.contention.check", { keys: ["file:b.txt"], actor: "ai:a" }),
  ];
  const closed = async <T>(path: string, work: () => Promise<T>): Promise<T> => {
    await chmod(path, 0);
    return work().finally(() => chmod(path, path.endsWith(".json") ? 0o600 : 0o700));
  };
  const places = [join(home, "private", `${id}.json`), join(home, "private")];
  for (const path of places) {
    const done = await closed(path, () => answers(dir, home, calls));
    for (const { value } of done) assert.equal(value.error, undefined, path);
    const wrote = await Promise.all(done.slice(0, 5).map(async ({ value }) => {
      const { actor = undefined, producedBy = actor, sig } = await store.get(value) as Json;
      return [producedBy.id, sig];
    }));
    assert.deepEqual(wrote, [["ai:a", undefined], ["ai:unknown", undefined], [id, undefined], ["ai:a", undefined], ["ai:a", undefined]]);
    for (const { told } of done.slice(0, 4)) assert.match(told, /Permission denied.*see to it that you can read them, so what was written now is not signed/);
    assert.match(done[4]!.told, /Permission denied.*so this is by ai:a/);
  }
  // 깨진 키 파일은 읽지 못한 것이 아니다. 전처럼 멈춘다.
  provision(home, dir, "ai:broken");
  await writeFile(join(home, "private", "ai:broken.json"), "{");
  const [broken] = await ask(dir, home, [put({ actor: { id: "ai:broken" } })]);
  assert.match(broken.error, /cannot be read as one/);
  await rm(join(home, "private", "ai:broken.json"));

  govern(dir, home, [id]);
  const before = await store.listOids();
  for (const path of places) {
    for (const { error } of await closed(path, () => ask(dir, home, calls.slice(0, 5)))) assert.match(error, /Permission denied|no local signing key/, path);
  }
  assert.deepEqual(await store.listOids(), before);
});

test("다른 대화에서 돌려도 같은 키의 검사는 자기 작업의 규칙을 채우지 않는다", async () => {
  const [home, elsewhere] = [fresh(), fresh()];
  const dir = await sample(home);
  const id = MADE.exec(ok(avcs(["commit", "-m", "m"], dir, home)).err)![1]!;
  provision(elsewhere, dir, "ai:other");
  const root = govern(dir, home, [id]);
  const card = fresh();
  await writeFile(card, ok(avcs(["key", "show", "ai:other"], dir, elsewhere)).out);
  ok(avcs(["member", "add", "ai:other", "--role", "proposer", "--root-key", root, "--public-key", card], dir, home));
  ok(avcs(["root", "add", `${root}.pub`], dir, elsewhere));
  const [one, two] = await ask(dir, home, [call("avcs.session.start", { intentOid: "" }, "t-1"), call("avcs.session.start", { intentOid: "" }, "t-2")]);
  assert.notEqual(one, two);
  const [op] = await ask(dir, home, [{ ...put({ sessionOid: one, actor: { id: "ai:a" }, effects: { changesBehavior: true } }), _meta: { threadId: "t-1" } }]);
  const check = (who: Json): Json => call("avcs.validate.run", { ops: [op], checks: [{ kind: "unit_test", command: "true" }], ...who }, "t-2");
  const files = async (): Promise<string[]> => (await ask(dir, home, [call("avcs.view.materialize", {})]))[0].files;
  // 다른 대화에서, 다른 이름으로 돌려도 같은 키다.
  for (const who of [{}, { actor: { id: "ai:b" } }]) {
    const [own] = await answers(dir, home, [check(who)]);
    assert.equal(own!.value.error, undefined);
    assert.match(own!.told, /Nobody vouches for their own work/);
    assert.ok(!(await files()).includes("b.txt"));
  }
  const [other] = await answers(dir, elsewhere, [check({ actor: { id: "ai:other" } })]);
  assert.equal(other!.value.error, undefined);
  assert.doesNotMatch(other!.told, /Nobody vouches/);
  assert.ok((await files()).includes("b.txt"));
});

test("`sync --watch` 는 같은 키라도 이름이 다른 에이전트의 작업이 오면 알린다", { skip: process.platform === "win32" }, async () => {
  const [home, hubDir] = [fresh(), fresh()];
  const [here, there] = [await sample(home), await sample(home)];
  await Repo.init(hubDir);
  const hub = await startHub({ repoDir: hubDir, port: 0, gated: false });
  try {
    /** `name` 이 대화 `t` 에서 `path` 를 쓴다. */
    const write = async (dir: string, name: string, path: string, content: string): Promise<void> => {
      const actor = { id: name };
      const [sessionOid] = await ask(dir, home, [call("avcs.session.start", { intentOid: "", actor }, "t")]);
      const [oid] = await ask(dir, home, [put({ sessionOid, actor, path, content })]);
      assert.equal(typeof oid, "string", oid.error);
    };
    await write(here, "ai:a", "other.txt", "1\n");
    await write(here, "ai:a", "same.txt", "1\n");
    await write(there, "ai:b", "other.txt", "2\n");
    await write(there, "ai:a", "same.txt", "2\n");
    ok(avcs(["remote", "add", "origin", hub.url], here, home));
    // 허브가 이 프로세스에 있어 기다리는 동안 답할 수 있어야 한다.
    const live = (args: string[], cwd: string, until?: string): Promise<string> => new Promise((done, fail) => {
      const child = spawn(RUST, args, { cwd, env: envOf(home), stdio: ["ignore", "ignore", "pipe"] });
      let err = "";
      child.stderr.on("data", (part) => {
        err += part;
        if (until && err.includes(until)) child.kill("SIGINT");
      });
      child.on("close", (code) => (code === 0 ? done(err) : fail(new Error(err))));
    });
    await live(["push", hub.url], there);
    const said = await live(["sync", "--watch"], here, '"event":"watch.synced"');
    const events = said.split("\n").filter((l) => l.startsWith("{")).map((l) => JSON.parse(l)).filter((e) => e.type === "contention");
    assert.deepEqual(events.map((e) => [e.key, e.localOps.map((o: Json) => o.otherName)]), [["file:other.txt", ["ai:a"]]], said);
  } finally {
    await hub.close();
  }
});
