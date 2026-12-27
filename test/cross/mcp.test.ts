// TS ↔ Rust MCP 서버 비교 — 같은 저장소에 같은 요청을 보내면 같은 답이 와야 한다.
//
// JSON 은 풀어서 견준다. 객체 안의 키 순서는 다를 수 있다.
import { after, test } from "node:test";
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import type { ChildProcess } from "node:child_process";
import { mkdir, mkdtemp, realpath, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { Repo } from "../../src/api/repo.ts";
import type { Actor, OperationBody } from "../../src/objects/types.ts";

const RUST = process.env.AVCS_BIN ?? fileURLToPath(new URL("../../target/debug/avcs", import.meta.url));
const TS = fileURLToPath(new URL("../../src/cli.ts", import.meta.url));
const scratch = await realpath(await mkdtemp(join(tmpdir(), "avcs-cross-mcp-")));
const children: ChildProcess[] = [];
after(async () => {
  for (const child of children) child.kill("SIGKILL");
  await rm(scratch, { recursive: true, force: true });
});

type Json = any;
type Client = { ask: (method: string, params?: Json) => Promise<Json>; heard: Json[]; stop: () => void };
/** 서버 하나를 띄우고 인사까지 마친다. `roots` 는 클라이언트가 일하는 폴더다. */
async function start(bin: string, args: string[], cwd: string, env: Record<string, string>, roots?: string[]): Promise<Client> {
  const child = spawn(bin, args, {
    cwd, stdio: ["pipe", "pipe", "ignore"],
    env: { ...process.env, AVCS_CONFIG_HOME: join(scratch, "home"), AVCS_MCP_WATCH_MS: "0", NODE_NO_WARNINGS: "1", ...env },
  });
  children.push(child);
  const waiting = new Map<string, (answer: Json) => void>();
  const heard: Json[] = [];
  const send = (message: Json): void => void child.stdin!.write(`${JSON.stringify({ jsonrpc: "2.0", ...message })}\n`);
  let rest = "";
  child.stdout!.setEncoding("utf8");
  child.stdout!.on("data", (chunk: string) => {
    const lines = (rest + chunk).split("\n");
    rest = lines.pop()!;
    for (const line of lines) {
      const message = JSON.parse(line);
      if (message.method === "roots/list") send({ id: message.id, result: { roots: (roots ?? []).map((r) => ({ uri: pathToFileURL(r).href })) } });
      else if (message.method) heard.push(message);
      else waiting.get(message.id)?.(message);
    }
  });
  let made = 0;
  const ask = (method: string, params: Json = {}): Promise<Json> => new Promise((resolve, reject) => {
    const id = `r${made++}`;
    const timer = setTimeout(() => reject(new Error(`${bin}: ${method} 에 답이 없다`)), 60_000);
    waiting.set(id, (answer) => { clearTimeout(timer); delete answer.id; resolve(answer); });
    send({ id, method, params });
  });
  const hello = await ask("initialize", { protocolVersion: "2025-06-18", capabilities: roots ? { roots: {} } : {}, clientInfo: { name: "t", version: "0" } });
  assert.equal(hello.result.serverInfo.name, "avcs");
  delete hello.result.serverInfo.version;
  heard.push(hello.result);
  send({ method: "notifications/initialized" });
  return { ask, heard, stop: () => child.kill("SIGKILL") };
}
const both = (cwd: string, env: Record<string, string>, roots?: string[]): Promise<[Client, Client]> => Promise.all([
  start(RUST, ["mcp"], cwd, env, roots),
  start(process.execPath, ["--experimental-strip-types", TS, "mcp"], cwd, env, roots),
]);

const alice: Actor = { kind: "ai_agent", id: "ai:a" };
const bob: Actor = { kind: "ai_agent", id: "ai:b" };
/** 겹친 고침, 이름 바꾸기, 증거, 결정, 임대, 워크스페이스, 라인이 있는 저장소. */
async function sample(name: string): Promise<{ dir: string; repo: Repo; oids: Record<string, string> }> {
  const dir = join(scratch, name);
  await mkdir(join(dir, "sub"), { recursive: true });
  const repo = await Repo.init(dir);
  const intentOid = await repo.createIntent({ title: "첫 일", owner: "human:h", constraints: ["c1", "c2"], allowedScopes: ["file:a.txt"] });
  const sessionOid = await repo.startSession({ intentOid, actor: alice });
  const op = (path: string, body: OperationBody, actor: Actor, causalDeps: string[], more = {}): Promise<string> =>
    repo.proposeOperation({ sessionOid, intentOid, actor, target: { entityKind: "file", entityId: path }, body, declaredPurpose: `${actor.id} 의 "${path}"`, causalDeps, ...more });
  const base = await repo.putBlob("1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n");
  const a = await op("a.txt", { kind: "put_file", path: "a.txt", blobOid: base }, alice, []);
  const two = await repo.putBlob("1\n둘\n3\n4\n5\n6\n7\n8\n9\n10\n11\n");
  const a2 = await op("a.txt", { kind: "edit_file", path: "a.txt", blobOid: two, baseBlobOid: base }, bob, [a]);
  const b = await op("b/한글.txt", { kind: "put_file", path: "b/한글.txt", blobOid: await repo.putBlob("x\n") }, alice, [a]);
  const c = await op("c.txt", { kind: "put_file", path: "c.txt", blobOid: await repo.putBlob("왼쪽\n") }, alice, [a]);
  const c2 = await op("c.txt", { kind: "put_file", path: "c.txt", blobOid: await repo.putBlob("오른쪽\n") }, bob, [a]);
  await op("w.txt", { kind: "put_file", path: "w.txt", blobOid: await repo.putBlob("w\n") }, alice, [a], { workspace: "topic" });
  await op("p.txt", { kind: "put_file", path: "p.txt", blobOid: await repo.putBlob("p\n") }, bob, [a], { private: true });
  await repo.attachEvidence({ forOps: [b], kind: "unit_test", result: "fail", producedBy: alice, command: "npm t", detail: "가".repeat(1600) });
  await repo.recordDecision({ conflictId: "file:b/한글.txt", chosenOps: [b], rejectedOps: [], reason: "r", decidedBy: { kind: "human", id: "human:h" }, futurePolicy: "늘 그렇게" });
  await repo.requestLease({ intentOid, sessionOid, actor: bob, writeScopes: ["file:a.txt"] });
  await repo.createLine("rel/1");
  return { dir, repo, oids: { intentOid, sessionOid, a, a2, b, c, c2, two, base, binary: await repo.putBlob(Buffer.from([1, 0, 2, 3])) } };
}

/** 답 안의 글을 풀어 놓는다. 상태의 순서만 다를 수 있다. */
function opened(answer: Json): Json {
  const text = answer.result?.content?.[0]?.text;
  if (text === undefined) return answer;
  const value = JSON.parse(text);
  value?.dropped?.sort((a: Json, b: Json) => (a.oid < b.oid ? -1 : 1));
  return { isError: answer.result.isError ?? false, value };
}
/** 오류의 문구는 달라도 되지만, 오류라는 것과 다음에 할 일은 같아야 한다. */
const failed = (answer: Json): Json => ({ isError: answer.isError, nextActions: answer.value.nextActions, hint: answer.value.hint });

test("읽는 도구는 두 구현의 답이 같다", async () => {
  const { dir, oids } = await sample("read");
  const [rust, ts] = await both(dir, { AVCS_REPO: join(dir, "sub") });
  assert.deepEqual(rust.heard, ts.heard);
  const same = async (name: string, args: Json = {}): Promise<Json> => {
    const [r, t] = (await Promise.all([rust, ts].map((s) => s.ask("tools/call", { name, arguments: args })))).map(opened);
    if (t.isError) assert.deepEqual(failed(r), failed(t), `${name} ${JSON.stringify(args)}: ${r.value.error} / ${t.value.error}`);
    else assert.deepEqual(r, t, `${name} ${JSON.stringify(args)}`);
    return r;
  };
  const key = "file:a.txt";
  for (const topic of [undefined, "workflow", "sync", "rules", "errors", "none"]) await same("avcs.guide", { topic });
  assert.equal((await same("avcs.conflict.list")).value.length, 1);
  await same("avcs.conflict.list", { view: "rel/1" });
  assert.ok((await same("avcs.view.materialize")).value.dropped.length > 0);
  await same("avcs.view.materialize", { filesLimit: 1 });
  await same("avcs.view.materialize", { pathsOnlyUnder: "b/", verbose: true });
  await same("avcs.view.materialize", { includeStatuses: ["accepted", "needs_decision"] });
  assert.equal((await same("avcs.view.materialize", { view: "none" })).isError, true);
  assert.equal((await same("avcs.intent.read", { intentOid: oids.intentOid })).value.title, "첫 일");
  assert.equal((await same("avcs.intent.read", { intentOid: "intent_00000000000000000000000000000000" })).isError, true);
  await same("avcs.intent.list");
  await same("avcs.line.list");
  assert.deepEqual((await same("avcs.workspace.list")).value.workspaces, ["topic"]);
  await same("avcs.key.list");
  assert.equal((await same("avcs.blame", { entityKey: key })).value.op, oids.a2);
  await same("avcs.blame", { entityKey: "file:none" });
  await same("avcs.blame", { entityKey: key, line: "rel/1" });
  const lines = (await same("avcs.blame.lines", { entityKey: key, path: "a.txt" })).value;
  assert.deepEqual([lines[0].op, lines[1].op, lines[10].op], [oids.a, oids.a2, oids.a2]);
  await same("avcs.blame.lines", { entityKey: key, path: "none" });
  assert.equal((await same("avcs.history", { entityKey: key })).value.length, 2);
  await same("avcs.history", { entityKey: key, limit: 1 });
  await same("avcs.history", { entityKey: key, cursor: oids.a });
  assert.equal((await same("avcs.decision.recall", { conflictKey: "file:b/한글.txt" })).value.decisions.length, 1);
  await same("avcs.decision.recall");
  assert.equal((await same("avcs.repair.context", { ops: [oids.b, oids.a] })).value.failures.length, 1);
  await same("avcs.repair.context", { ops: [oids.a] });
  await same("avcs.diff", { viewA: "main", viewB: "rel/1" });
  await same("avcs.diff", { viewA: "rel/1", viewB: "main", format: "patch" });
  await same("avcs.diff", { viewA: "rel/1", viewB: "main", format: "patch", path: "a.txt" });
  const warned = (await same("avcs.contention.check", { keys: [key, "file:c.txt", "file:p.txt"], actor: "ai:a" })).value;
  assert.ok(warned.length > 0);
  assert.ok(!JSON.stringify(warned).includes("p.txt"), "비공개 작업은 알리지 않는다");
  await same("avcs.contention.check", { sessionOid: oids.sessionOid, acrossLines: true });
  await same("avcs.governance.status");
  await same("avcs.governance.status", { as: "human:h", checkpointOid: "checkpoint_0" });
  for (const oid of [oids.a, oids.two, oids.binary, oids.intentOid]) await same("avcs.object.show", { oid });
  await same("avcs.object.show", { oid: oids.binary, maxBytes: 2 });
  await same("avcs.object.show", { oid: oids.two, maxBytes: 3 });
  for (const range of [{ start: 2, end: 3 }, { start: 9 }, { end: 1 }, { start: 90 }, { start: 3, end: 2 }]) await same("avcs.object.show", { oid: oids.two, lines: range });
  assert.equal((await same("avcs.object.show", { oid: "nothing" })).isError, true);
  const pack = (await same("avcs.context.build", { paths: ["a.txt", "b/한글.txt", "c.txt"] })).value;
  assert.deepEqual(pack.risks.map((r: Json) => r.kind).sort(), ["conflict", "lease"]);
  await same("avcs.context.build", { intentOid: oids.intentOid });
  for (const maxBytes of [1, 600, 900, 1400]) await same("avcs.context.build", { paths: ["a.txt", "c.txt"], maxBytes });
  assert.equal((await same("avcs.context.build")).isError, true);
  const counted = opened(await rust.ask("tools/call", { name: "avcs.metrics", arguments: {} })).value;
  assert.ok(counted.counters["materialize.calls"] > 0);
});

test("목록·자료·프롬프트와 모르는 요청은 두 구현의 답이 같다", async () => {
  const { dir, oids } = await sample("rest");
  const [rust, ts] = await both(dir, { AVCS_REPO: dir });
  const same = async (method: string, params: Json = {}): Promise<Json> => {
    const [r, t] = await Promise.all([rust, ts].map((s) => s.ask(method, params)));
    assert.deepEqual(r, t, `${method} ${JSON.stringify(params)}`);
    return r;
  };
  const [r, t] = await Promise.all([rust, ts].map(async (s) => (await s.ask("tools/list")).result.tools as Json[]));
  const names = new Set(r!.map((tool) => tool.name));
  assert.deepEqual(r, t!.filter((tool) => names.has(tool.name)));
  const missing = t!.find((tool) => !names.has(tool.name));
  if (missing) assert.match((await rust.ask("tools/call", { name: missing.name, arguments: {} })).error.message, /not in the Rust version yet/);
  for (const method of ["ping", "resources/list", "prompts/list", "none", "resources/templates/list"]) await same(method);
  await same("logging/setLevel", { level: "warning" });
  await same("tools/call", { name: "avcs.none", arguments: {} }).then((a) => assert.ok(a.error));
  for (const uri of ["avcs://guide", "avcs://view/main/head", "avcs://view/rel%2F1/head", "avcs://view/main/conflicts", "avcs://view/main/context", "avcs://none"]) {
    const [r, t] = await Promise.all([rust, ts].map((s) => s.ask("resources/read", { uri })));
    const read = (a: Json): Json => (a.result ? { ...a.result.contents[0], text: JSON.parse(a.result.contents[0].text) } : a);
    assert.deepEqual(read(r), read(t), uri);
  }
  await same("prompts/get", { name: "avcs.propose-change", arguments: { intentOid: oids.intentOid, paths: "a.txt" } });
  await same("prompts/get", { name: "avcs.review-change" });
  await same("prompts/get", { name: "avcs.none" });
  for (const [name, args] of [["avcs.onboard", {}], ["avcs.resolve-repair", { ops: `${oids.b}, ${oids.a}` }]] as const) {
    const [r, t] = await Promise.all([rust, ts].map(async (s) => (await s.ask("prompts/get", { name, arguments: args })).result.messages[0].content.text as string));
    const parts = (text: string): Json[] => [text.split("\n\n")[0], JSON.parse(text.slice(text.indexOf("\n\n")))];
    assert.deepEqual(parts(r!), parts(t!), name);
  }
});

test("저장소를 cwd, 클라이언트의 폴더, 서버의 폴더 순으로 찾는다", async () => {
  const one = await sample("one");
  const two = await sample("two");
  const none = join(scratch, "none");
  await mkdir(none);
  const intents = async (s: Client, args: Json): Promise<Json> => {
    const a = await s.ask("tools/call", { name: "avcs.intent.list", arguments: args });
    return a.error ? a.error : opened(a).value.map((i: Json) => i.oid);
  };
  const [rust, ts] = await both(none, { AVCS_REPO: "" }, [none, one.dir]);
  for (const s of [rust, ts]) {
    assert.deepEqual(await intents(s, {}), [one.oids.intentOid]);
    assert.deepEqual(await intents(s, { cwd: join(two.dir, "sub") }), [two.oids.intentOid]);
  }
  const [r, t] = await Promise.all((await both(none, { AVCS_REPO: "" })).map((s) => intents(s, { cwd: "/" })));
  assert.deepEqual(r, t);
  assert.match(r.message, /could not locate an AVCS repo/);
});

test("새 충돌과 새 작업을 알린다", async () => {
  const { dir, repo, oids } = await sample("watch");
  const servers = await both(dir, { AVCS_REPO: dir, AVCS_MCP_WATCH_MS: "200" });
  for (const s of servers) {
    s.heard.length = 0;
    await s.ask("tools/call", { name: "avcs.intent.list", arguments: {} });
  }
  await new Promise((r) => setTimeout(r, 4000));
  for (const actor of [alice, bob]) {
    await repo.proposeOperation({
      sessionOid: oids.sessionOid!, intentOid: oids.intentOid!, actor, target: { entityKind: "file", entityId: "new.txt" },
      body: { kind: "put_file", path: "new.txt", blobOid: await repo.putBlob(`${actor.id}\n`) }, declaredPurpose: "new", causalDeps: [oids.a!],
    });
  }
  const types = (s: Client): string[] => s.heard.map((m) => m.params.data?.type ?? m.params.uri);
  for (const until = Date.now() + 30_000; Date.now() < until && !servers.every((s) => ["objects-arrived", "conflict-opened"].every((type) => types(s).includes(type)));) await new Promise((r) => setTimeout(r, 200));
  for (const s of servers) {
    for (const type of ["objects-arrived", "conflict-opened", "avcs://view/main/conflicts"]) assert.ok(types(s).includes(type), `${type}: ${types(s)}`);
  }
});
