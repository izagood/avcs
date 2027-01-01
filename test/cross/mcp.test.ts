// TS ↔ Rust MCP 서버 비교 — 같은 저장소에 같은 요청을 보내면 같은 답이 와야 한다.
//
// JSON 은 풀어서 견준다. 객체 안의 키 순서는 다를 수 있다.
import { after, test } from "node:test";
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import type { ChildProcess } from "node:child_process";
import { cp, mkdir, mkdtemp, readFile, realpath, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { fileURLToPath, pathToFileURL } from "node:url";
import { Repo } from "../../reference/src/api/repo.ts";
import { generateKeypair } from "../../reference/src/core/identity.ts";
import { startHub } from "../../reference/src/hub/hubServer.ts";
import type { Actor, OperationBody } from "../../reference/src/objects/types.ts";

const RUST = process.env.AVCS_BIN ?? fileURLToPath(new URL("../../target/debug/avcs", import.meta.url));
const TS = fileURLToPath(new URL("../../reference/src/cli.ts", import.meta.url));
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

test("쓰는 도구는 두 구현이 같은 것을 쓰고 같게 답한다", async () => {
  const { dir: first, repo, oids } = await sample("write");
  await repo.addSharedPath({ path: "deps", keyFrom: ["a.txt"] });
  const second = join(scratch, "write-ts");
  await cp(first, second, { recursive: true });
  const servers = await Promise.all([
    start(RUST, ["mcp"], first, { AVCS_REPO: first, AVCS_CONFIG_HOME: join(scratch, "home-rust") }),
    start(process.execPath, ["--experimental-strip-types", TS, "mcp"], second, { AVCS_REPO: second, AVCS_CONFIG_HOME: join(scratch, "home-ts") }),
  ]);
  const outs = [join(scratch, "out0"), join(scratch, "out1")];
  const places = [[first, second], outs, [join(scratch, "home-rust"), join(scratch, "home-ts")]];
  // 새로 쓴 것의 oid 는 시각 때문에 다르므로 나온 차례로 부른다.
  const seen = [new Map<string, string>(), new Map<string, string>()];
  const plain = (value: Json, n: number): Json => {
    if (typeof value === "string") {
      return places.reduce((text, of) => text.replaceAll(of[n]!, "<dir>"), value).replace(/\b[a-z]+_[0-9a-f]{32}\b/g, (oid) => {
        if (!seen[n]!.has(oid)) seen[n]!.set(oid, `#${seen[n]!.size}`);
        return seen[n]!.get(oid)!;
      }).replace(/\boperation_[0-9a-f]{6}\b/g, "<short>");
    }
    if (Array.isArray(value)) return value.map((v) => plain(v, n));
    if (value === null || typeof value !== "object") return value;
    // 참조 구현은 대화 번호를 적지 않는다. auto-key.test.ts 가 본다.
    const times = ["conversation", "createdAt", "startedAt", "acquiredAt", "expiresAt", "expires_at"];
    return Object.fromEntries(Object.keys(value).sort().filter((k) => !times.includes(k)).map((k) => [plain(k, n), plain(value[k], n)]));
  };
  type Given = Json | ((n: number) => Json);
  const call = async (name: string, args: Given): Promise<Json[]> => {
    const answers = await Promise.all(servers.map(async (s, n) => opened(await s.ask("tools/call", { name, arguments: typeof args === "function" ? args(n) : args }))));
    if (answers[1].isError) assert.deepEqual(failed(answers[0]), failed(answers[1]), `${name}: ${answers[0].value.error} / ${answers[1].value.error}`);
    else assert.deepEqual(plain(answers[0], 0), plain(answers[1], 1), name);
    return answers.map((a) => a.value);
  };
  /** 부르고, 쓴 것도 견준다. */
  const made = async (name: string, args: Given, pick = (v: Json): string => v): Promise<string[]> => {
    const all = (await call(name, args)).map(pick);
    await call("avcs.object.show", (n: number) => ({ oid: all[n] }));
    return all;
  };
  const intent = await made("avcs.intent.create", { title: "일", owner: "human:h", kind: "bugfix", priority: "high", constraints: ["c"], successCriteria: ["s"], allowedScopes: ["file:a.txt"] });
  await made("avcs.intent.create", { title: "작은 일", owner: "human:h" });
  const actor = { kind: "ai_agent", id: "ai:c", model: "m" };
  const session = await made("avcs.session.start", (n: number) => ({ intentOid: intent[n], actor, summary: "요약", openedEntities: ["file:a.txt"] }));
  const common = (n: number): Json => ({ sessionOid: session[n], intentOid: intent[n], actor, declaredPurpose: "까닭" });
  const put = await made("avcs.operation.propose", (n: number) => ({ ...common(n), path: "new/파일.txt", content: "새\n", causalDeps: [oids.a2], effects: { changesBehavior: true, reads: ["file:a.txt"] } }));
  await made("avcs.operation.propose", (n: number) => ({ ...common(n), path: "a.txt", content: "하나\n둘\n", baseBlobOid: oids.two, causalDeps: [oids.a2] }));
  await made("avcs.operation.propose", (n: number) => ({ ...common(n), path: "b/한글.txt", content: "x\ny\n", baseText: "x\n", causalDeps: [oids.b], line: "main" }));
  await made("avcs.operation.propose", (n: number) => ({ ...common(n), path: "t.txt", content: "t\n", workspace: "topic2", causalDeps: [] }));
  const warned = await made("avcs.operation.propose", (n: number) => ({ ...common(n), path: "c.txt", content: "셋\n", warnContention: true }), (v) => v.oid);
  await made("avcs.operation.backport", { sourceOpOid: oids.b, targetLine: "rel/1" });
  await made("avcs.operation.backport", (n: number) => ({ sourceOpOid: warned[n], targetLine: "rel/1", actor }));
  await call("avcs.operation.backport", { sourceOpOid: oids.b, targetLine: "none" });
  await made("avcs.evidence.attach", (n: number) => ({ forOps: [put[n]], kind: "unit_test", result: "pass", actor: { kind: "ci_bot", id: "ci:x" }, command: "t", detail: "d" }));
  await call("avcs.workspace.land", { name: "topic2" });
  await call("avcs.workspace.land", { name: "topic2" });
  await made("avcs.line.create", { name: "rel/2" });
  await made("avcs.line.create", { name: "rel/3", fromLine: "rel/2" });
  await call("avcs.line.create", { name: "rel/2" });
  await made("avcs.checkpoint.create", {});
  await made("avcs.checkpoint.create", { view: "rel/1", summary: "요약" });
  const lease = (n: number): Json => ({ intentOid: intent[n], sessionOid: session[n], actor });
  await call("avcs.lease.request", (n: number) => ({ ...lease(n), writeScopes: ["file:a.txt"] }));
  await made("avcs.lease.request", (n: number) => ({ ...lease(n), writeScopes: ["file:z.txt"], mode: "shared", ttlMs: 60_000 }), (v) => v.leaseOid);
  assert.equal((await call("avcs.key.provision", { actor: { kind: "human", id: "human:h" } }))[0].created, true);
  assert.equal((await call("avcs.key.provision", { actor: { kind: "human", id: "human:h" } }))[0].created, false);
  await call("avcs.key.list", {});
  await call("avcs.decision.record", { conflictId: "file:c.txt", reason: "r", actor });
  await call("avcs.decision.record", { conflictId: "file:c.txt", reason: "r", actor: { kind: "human", id: "human:none" } });
  await call("avcs.decision.record", { conflictId: "file:c.txt", chosenOps: [oids.c], rejectedOps: [oids.c2], reason: "r", actor: { kind: "human", id: "human:h" } });
  await call("avcs.key.provision", { actor: { kind: "ai_agent", id: "ai:p" } });
  await call("avcs.approval.record", { checkpointOid: "checkpoint_00000000000000000000000000000000", by: "ai:p" });

  const out = (n: number): string => outs[n]!;
  for (let i = 0; i < 2; i++) assert.equal((await call("avcs.workspace.project", (n: number) => ({ out: out(n), name: "topic" })))[0].shared.length, 1);
  for (const path of ["a.txt", "new/파일.txt", "w.txt"]) assert.equal(await readFile(join(out(0), path), "utf8"), await readFile(join(out(1), path), "utf8"), path);

  const checks = [["lint", "cat new/파일.txt; echo e >&2"], ["unit_test", "exit 3"], ["parse", "no-such-command-at-all"], ["benchmark", "yes a | head -c 9000"]].map(([kind, command]) => ({ kind, command }));
  const results = await call("avcs.validate.run", (n: number) => ({ ops: [put[n]], ciActor: actor, checks }));
  for (const i of checks.keys()) {
    const shown = await Promise.all(servers.map(async (s, n) => plain(opened(await s.ask("tools/call", { name: "avcs.object.show", arguments: { oid: results[n]![i] } })), n)));
    assert.deepEqual(shown[0], shown[1], checks[i]!.command);
  }
  await call("avcs.validate.run", (n: number) => ({ ops: [put[n]], ciActor: actor, dir: out(n), checks: [{ kind: "lint", command: "test -f a.txt" }] }));
  await call("avcs.view.materialize", { includeStatuses: ["accepted", "proposed"] });
});

/** 부르고, 답과 답에 덧붙은 알림을 준다. */
async function told(server: Client, name: string, args: Json): Promise<{ isError: boolean; value: Json; warnings: string[] }> {
  const answer = await server.ask("tools/call", { name, arguments: args });
  const more = answer.result.content[1]?.text;
  return { ...opened(answer), warnings: more ? JSON.parse(more).warnings : [] };
}

/** root 키와 멤버가 있는 저장소와, 두 구현이 그 사본에서 띄운 서버. 이 기기에는 `ai:nokey` 의 키만 없다. */
async function governed(name: string) {
  const at = join(scratch, name);
  const dirs = [join(at, "rust"), join(at, "ts")] as const;
  await mkdir(dirs[0], { recursive: true });
  const repo = await Repo.init(dirs[0]);
  const root = { keyId: "root", ...generateKeypair() };
  const roles = { "ai:a": "proposer", "ai:b": "proposer", "ai:reader": "reader", "ai:nokey": "proposer", "ai:listed": "proposer", "ci:x": "proposer", "human:h": "admin", "ai:lead": "maintainer", bob: "proposer", "ai:twin": "proposer",
    "ai_agent:claude": "proposer", "ci_bot:runner": "proposer", "ai_agent:listed": "proposer", "ai_agent:twin": "proposer",
    "ai:same": "proposer", "ai_agent:same": "proposer", "ai:pair": "proposer", "ai_agent:pair": "proposer" } as const;
  /** 키가 앞의 다른 멤버와 같은 이름. */
  const shares: Record<string, string> = {
    "ai:twin": "human:h", "ai_agent:twin": "human:h", "ai:same": "ai:listed", "ai_agent:same": "ai_agent:listed", "ai_agent:pair": "ai:pair" };
  const keys: Record<string, { publicKey: string; privateKey: string }> = {};
  for (const [id, role] of Object.entries(roles)) {
    keys[id] = shares[id] ? keys[shares[id]]! : generateKeypair();
    const actorKind = id === "human:h" || id.endsWith(":listed") ? "human" : id.startsWith("ci") ? "ci_bot" : "ai_agent";
    await repo.registerMembership({ actorId: id, publicKey: keys[id].publicKey, role, actorKind, root });
  }
  keys["ai:stranger"] = generateKeypair();
  const homes = [join(at, "home-rust"), join(at, "home-ts")] as const;
  for (const home of homes) {
    await mkdir(join(home, "private"), { recursive: true });
    for (const [id, key] of Object.entries(keys)) {
      if (id !== "ai:nokey") await writeFile(join(home, "private", `${id}.json`), JSON.stringify({ actorId: id, privateKey: key.privateKey }), { mode: 0o600 });
    }
  }
  const intentOid = await repo.createIntent({ title: "일", owner: "human:h" });
  const sessionOid = await repo.startSession({ intentOid, actor: alice });
  /** 멤버인 `by` 가 서명했거나, 아무도 서명하지 않은 작업. */
  const op = async (path: string, by: string, signs: boolean, more = {}): Promise<string> => repo.proposeOperation({
    sessionOid, intentOid, actor: { kind: "ai_agent", id: by }, target: { entityKind: "file", entityId: path }, causalDeps: [], declaredPurpose: path,
    body: { kind: "put_file", path, blobOid: await repo.putBlob(`${path}\n`) }, ...(signs ? { signWith: { keyId: by, privateKey: keys[by]!.privateKey } } : {}), ...more,
  });
  const oids = { base: await op("base.txt", "ai:b", true) };
  const start2 = async (more: Record<string, string> = {}): Promise<[Client, Client]> => {
    await cp(dirs[0], dirs[1], { recursive: true });
    const file = join(at, "root.pub");
    await writeFile(file, root.publicKey);
    const added = spawnSync(RUST, ["root", "add", file], { cwd: dirs[0], env: { ...process.env, AVCS_CONFIG_HOME: homes[0] }, encoding: "utf8" });
    assert.equal(added.status, 0, added.stderr);
    return Promise.all([
      start(RUST, ["mcp"], dirs[0], { AVCS_REPO: dirs[0], AVCS_CONFIG_HOME: homes[0], ...more }),
      start(process.execPath, ["--experimental-strip-types", TS, "mcp"], dirs[1], { AVCS_REPO: dirs[1], AVCS_CONFIG_HOME: homes[1], ...more }),
    ]);
  };
  const files = async (s: Client, view = "main"): Promise<string[]> => (await told(s, "avcs.view.materialize", { view })).value.files;
  const count = async (): Promise<number> => (await (await Repo.open(dirs[0])).store.listOids()).length;
  return { dirs, op, oids, start: start2, files, count, common: { sessionOid, intentOid, declaredPurpose: "까닭" } };
}

test("멤버가 있는 저장소에서 에이전트가 쓴 작업은 두 구현에서 뷰에 들어간다", async () => {
  const g = await governed("members");
  const servers = await g.start();
  const seen: Json[] = [];
  for (const s of servers) {
    const ok = async (name: string, args: Json): Promise<Json> => {
      const done = await told(s, name, args);
      assert.equal(done.isError, false, `${name}: ${done.value?.error}`);
      assert.deepEqual(done.warnings, [], name);
      return done.value;
    };
    const actor = { id: "ai:a" };
    const made = await ok("avcs.operation.propose", { ...g.common, actor, path: "new.txt", content: "새\n", causalDeps: [g.oids.base], effects: { changesBehavior: true } });
    const own = { ...g.common, actor, causalDeps: [g.oids.base] };
    await ok("avcs.operation.propose", { ...own, path: "w.txt", content: "w\n", workspace: "topic" });
    const before = await g.files(s);
    // 새 파일이 있어야 통과하는 검사다.
    const run = { ops: [made], project: true, view: "main", checks: [{ kind: "unit_test", command: "test -f base.txt && test -f plain.txt" }] };
    const plain = await ok("avcs.operation.propose", { ...own, path: "plain.txt", content: "p\n" });
    const [found] = await ok("avcs.validate.run", { ...run, ops: [made, plain], ciActor: { kind: "ci_bot", id: "ci:x" } });
    const said = (await ok("avcs.object.show", { oid: found })).object;
    const after = await g.files(s);
    const landed = await ok("avcs.workspace.land", { name: "topic" });
    await ok("avcs.line.create", { name: "rel" });
    await ok("avcs.operation.propose", { ...own, path: "late.txt", content: "l\n" });
    const late = await ok("avcs.operation.propose", { ...own, path: "port.txt", content: "l\n" });
    await ok("avcs.operation.backport", { sourceOpOid: late, targetLine: "rel" });
    await ok("avcs.operation.backport", { sourceOpOid: g.oids.base, targetLine: "rel", actor });
    await ok("avcs.evidence.attach", { forOps: [late], kind: "lint", result: "pass", actor: { kind: "ci_bot", id: "ci:x" } });
    const point = (await ok("avcs.object.show", { oid: await ok("avcs.checkpoint.create", {}) })).object;
    seen.push({ before, result: said.result, after, landed, main: await g.files(s), rel: await g.files(s, "rel"), tree: point.treeHash, lint: point.evidence.lint });
  }
  assert.deepEqual(seen[0], seen[1]);
  assert.deepEqual(seen[0].before, ["base.txt"], "검사가 있어야 받는 작업이다");
  assert.equal(seen[0].result, "pass");
  assert.deepEqual(seen[0].after, ["base.txt", "new.txt", "plain.txt"]);
  assert.deepEqual(seen[0].main, ["base.txt", "late.txt", "new.txt", "plain.txt", "port.txt", "w.txt"]);
  assert.ok(seen[0].rel.includes("port.txt"));
});

test("`ai_agent:` 와 `ci_bot:` 으로 시작하는 이름도 서명되어 뷰에 들어간다", async () => {
  const g = await governed("names");
  const agent = { kind: "ai_agent", id: "ai_agent:claude" };
  const ci = { kind: "ci_bot", id: "ci_bot:runner" };
  const seen: Json[] = [];
  for (const [n, s] of (await g.start()).entries()) {
    const ok = async (name: string, args: Json): Promise<Json> => {
      const done = await told(s, name, args);
      assert.equal(done.isError, false, `${name}: ${done.value?.error}`);
      assert.deepEqual(done.warnings, [], name);
      return done.value;
    };
    const own = { ...g.common, causalDeps: [g.oids.base] };
    const made = await ok("avcs.operation.propose", { ...own, actor: agent, path: "agent.txt", content: "a\n", effects: { changesBehavior: true } });
    const byCi = await ok("avcs.operation.propose", { ...own, actor: ci, path: "ci.txt", content: "c\n" });
    const before = await g.files(s);
    const [run] = await ok("avcs.validate.run", { ops: [made], ciActor: ci, checks: [{ kind: "unit_test", command: "true" }] });
    const lint = await ok("avcs.evidence.attach", { forOps: [made], kind: "lint", result: "pass", actor: ci });
    seen.push({ before, after: await g.files(s) });
    if (n > 0) continue;
    const { store } = await Repo.open(g.dirs[0]);
    for (const [oid, by] of [[made, agent.id], [byCi, ci.id], [run, ci.id], [lint, ci.id]]) {
      assert.equal((await store.get(oid) as Json).sig?.keyId, by);
    }
  }
  assert.deepEqual(seen[0], seen[1]);
  assert.deepEqual(seen[0], { before: ["base.txt", "ci.txt"], after: ["agent.txt", "base.txt", "ci.txt"] });
});

test("사람이 쓴 작업을 옮길 때 `actor` 가 없으면 적으라고 알리고, 적으면 그 이름으로 옮긴다", async () => {
  const g = await governed("ported");
  const actor = { kind: "human", id: "human:h" };
  const source = await g.op("person.txt", "human:h", true, { actor });
  const [rust] = await g.start();
  const before = await g.count();
  const args = { sourceOpOid: source, targetLine: "main" };
  const bare = await told(rust, "avcs.operation.backport", args);
  assert.equal(bare.isError, true);
  assert.match(bare.value.error, /human:h is a person.*name in `actor` the agent/);
  // 이미 적었으면 적으라고 하지 않는다.
  const named = await told(rust, "avcs.operation.backport", { ...args, actor });
  assert.equal(named.isError, true);
  assert.doesNotMatch(named.value.error, /name in `actor`/);
  assert.equal(await g.count(), before);
  const done = await told(rust, "avcs.operation.backport", { ...args, actor: { id: "ai_agent:claude" } });
  assert.equal(done.isError, false, done.value?.error);
});

test("효력이 없을 것과 사람 이름으로 쓰는 것은 거절하고 아무것도 쓰지 않는다", async () => {
  const g = await governed("refused");
  const [rust] = await g.start();
  const before = await g.count();
  const refused: [string, Json, RegExp][] = [
    ["키가 없음", { id: "ai:nokey" }, /no local signing key/],
    ["멤버가 아님", { id: "ai:stranger" }, /would not count/],
    ["역할이 모자람", { id: "ai:reader" }, /would not count/],
    ["이름이 없음", undefined, /no local signing key/],
    ["사람", { kind: "human", id: "human:h" }, /is a person/],
    ["사람의 이름을 에이전트라고 함", { kind: "ai_agent", id: "human:h" }, /is a person/],
    ["에이전트의 이름을 사람이라고 함", { kind: "human", id: "ai:a" }, /is a person/],
    ["에이전트의 이름을 CI 라고 함", { kind: "ci_bot", id: "ai:a" }, /not the name of a ci_bot/],
    ["무엇인지 말하지 않는 이름", { kind: "ai_agent", id: "bob" }, /does not say otherwise/],
    ["사람의 키로 적힌 이름", { id: "ai:listed" }, /is a person/],
    ["사람과 같은 키", { id: "ai:twin" }, /also that of human:h/],
    ["`ai_agent:` 이름을 사람이라고 함", { kind: "human", id: "ai_agent:claude" }, /is a person/],
    ["`ai_agent:` 이름을 CI 라고 함", { kind: "ci_bot", id: "ai_agent:claude" }, /not the name of a ci_bot/],
    ["사람의 키로 적힌 `ai_agent:` 이름", { id: "ai_agent:listed" }, /is a person/],
    ["사람과 같은 키의 `ai_agent:` 이름", { id: "ai_agent:twin" }, /also that of human:h/],
    ["사람으로 적힌 `ai:` 이름과 같은 키", { id: "ai:same" }, /also that of ai:listed/],
    ["사람으로 적힌 `ai_agent:` 이름과 같은 키", { id: "ai_agent:same" }, /also that of ai_agent:listed/],
  ];
  const marker = join(scratch, "ran");
  for (const [what, actor, why] of refused) {
    const calls: [string, Json][] = [
      ["avcs.operation.propose", { ...g.common, actor, path: "x.txt", content: "x\n" }],
      ["avcs.operation.backport", { sourceOpOid: g.oids.base, targetLine: "main", actor: actor ?? {} }],
      ["avcs.evidence.attach", { forOps: [g.oids.base], kind: "unit_test", result: "pass", actor }],
      ["avcs.validate.run", { ops: [g.oids.base], ciActor: actor, checks: [{ kind: "lint", command: `touch '${marker}'` }] }],
    ];
    for (const [name, args] of calls) {
      const done = await told(rust, name, args);
      assert.equal(done.isError, true, `${name}: ${what}`);
      assert.match(done.value.error, why, `${name}: ${what}`);
    }
  }
  assert.equal(await g.count(), before);
  await assert.rejects(readFile(marker), "검사도 돌리지 않는다");
});

test("승인과 착지도 사람의 이름이면 멤버가 없어도 거절하고 아무것도 하지 않는다", async () => {
  const g = await governed("by-person");
  const [rust] = await g.start();
  const free = join(scratch, "by-person-free");
  await mkdir(free);
  const repo = await Repo.init(free);
  const before = [await g.count(), (await repo.store.listOids()).length];
  const checkpointOid = "checkpoint_00000000000000000000000000000000";
  const both = async (by: string, server: Client, why: RegExp): Promise<void> => {
    for (const [name, args] of [["avcs.approval.record", { checkpointOid, by }], ["avcs.sync.land", { by }]] as const) {
      const done = await told(server, name, args);
      assert.equal(done.isError, true, `${name}: ${by}`);
      assert.match(done.value.error, why, `${name}: ${by}`);
      assert.equal(done.value.hint, undefined, `${name}: ${by}`);
    }
  };
  for (const by of ["human:h", "bob", "ai:listed", "ai_agent:listed"]) await both(by, rust, /is a person or does not say otherwise/);
  for (const by of ["ai:twin", "ai_agent:twin"]) await both(by, rust, /also that of human:h/);
  const other = await start(RUST, ["mcp"], free, { AVCS_REPO: free, AVCS_CONFIG_HOME: join(scratch, "by-person", "home-rust") });
  for (const by of ["human:h", "human:nobody", "bob"]) await both(by, other, /is a person or does not say otherwise/);
  assert.deepEqual([await g.count(), (await repo.store.listOids()).length], before);
  const landed = await told(rust, "avcs.sync.land", { by: "ai:lead" });
  assert.equal(landed.value.landed, true, JSON.stringify(landed));
});

test("체크포인트를 내는 것도 에이전트와 CI 만 하고, 거절하면 허브에 묻지도 쓰지도 않는다", async () => {
  const g = await governed("submit-person");
  const [rust] = await g.start();
  const free = join(scratch, "submit-person-free");
  await mkdir(free);
  const repo = await Repo.init(free);
  const other = await start(RUST, ["mcp"], free, { AVCS_REPO: free, AVCS_CONFIG_HOME: join(scratch, "submit-person", "home-rust") });
  let asked = 0;
  const deaf = createServer((_, res) => { asked++; res.writeHead(500).end(); });
  await new Promise<void>((done) => deaf.listen(0, "127.0.0.1", done));
  const remote = `http://127.0.0.1:${(deaf.address() as AddressInfo).port}`;
  const hubDir = join(scratch, "submit-person-hub");
  await mkdir(hubDir);
  await Repo.init(hubDir);
  const hub = await startHub({ repoDir: hubDir, port: 0, gated: false });
  try {
    const counts = async (): Promise<number[]> => [await g.count(), (await repo.store.listOids()).length];
    const before = await counts();
    const refused = async (server: Client, id: string, why: RegExp): Promise<void> => {
      for (const more of [{}, { checkpoint: "checkpoint_00000000000000000000000000000000" }]) {
        const done = await told(server, "avcs.integration.submit", { actor: { kind: "ai_agent", id }, remote, ...more });
        assert.equal(done.isError, true, id);
        assert.match(done.value.error, why, id);
      }
    };
    const person = /is a person or does not say otherwise.*`avcs submit`/;
    for (const id of ["human:h", " human:h", "HUMAN:h", "", "bob"]) for (const server of [rust, other]) await refused(server, id, person);
    for (const id of ["ai:listed", "ai_agent:listed"]) await refused(rust, id, person);
    for (const id of ["ai:twin", "ai_agent:twin"]) await refused(rust, id, /also that of human:h/);
    assert.deepEqual(await counts(), before);
    assert.equal(asked, 0);

    // 에이전트와 CI 의 이름은 허브까지 간다.
    assert.equal((await told(rust, "avcs.integration.submit", { actor: { id: "ai:a" }, remote })).isError, true);
    assert.ok(asked > 0);
    for (const [server, id] of [[rust, "ai:a"], [rust, "ci:x"], [other, "ai:a"]] as const) {
      const sent = await told(server, "avcs.integration.submit", { actor: { id }, remote: hub.url });
      assert.equal(sent.value.verdict, "advanced", `${id}: ${JSON.stringify(sent)}`);
    }
  } finally {
    await hub.close();
    deaf.close();
  }
});

test("키를 나누는 멤버가 모두 에이전트면 서명되어 뷰에 들어간다", async () => {
  const g = await governed("pair");
  const [rust] = await g.start();
  for (const [id, path] of [["ai:pair", "p1.txt"], ["ai_agent:pair", "p2.txt"]] as const) {
    const done = await told(rust, "avcs.operation.propose", { ...g.common, actor: { id }, path, content: "p\n" });
    assert.equal(done.isError, false, `${id}: ${done.value?.error}`);
    assert.deepEqual(done.warnings, [], id);
  }
  assert.deepEqual(await g.files(rust), ["base.txt", "p1.txt", "p2.txt"]);
});

test("멤버가 서명하지 않은 작업이 빠지면 알리고, 그 작업의 검사는 거절한다", async () => {
  const g = await governed("held");
  const loose = await g.op("loose.txt", "ai:a", false);
  await g.op("mixed1.txt", "ai:b", true, { workspace: "mixed" });
  await g.op("mixed2.txt", "ai:b", false, { workspace: "mixed" });
  await g.op("none.txt", "ai:b", false, { workspace: "none" });
  const [rust] = await g.start();
  const before = await g.count();
  const checks = [{ kind: "unit_test", command: "true" }];
  for (const [name, args, why] of [
    ["avcs.validate.run", { ops: [loose], ciActor: { id: "ci:x" }, checks }, /not in the files of main/],
    ["avcs.workspace.land", { name: "none" }, /nothing was landed/],
    // 서명이 없으면 `ai:a` 가 쓴 것인지 모른다.
    ["avcs.operation.backport", { sourceOpOid: loose, targetLine: "main" }, /name the actor/],
  ] as const) {
    const done = await told(rust, name, args);
    assert.equal(done.isError, true, name);
    assert.match(done.value.error, why);
  }
  assert.equal(await g.count(), before);
  for (const [name, args] of [
    ["avcs.validate.run", { ops: [g.oids.base], ciActor: { id: "ci:x" }, checks }],
    ["avcs.checkpoint.create", {}],
    ["avcs.line.create", { name: "rel" }],
    ["avcs.workspace.project", { out: join(scratch, "held-out") }],
    ["avcs.workspace.land", { name: "mixed" }],
  ] as const) {
    const done = await told(rust, name, args);
    assert.equal(done.isError, false, `${name}: ${done.value?.error}`);
    assert.equal(done.warnings.length, 1, name);
    assert.match(done.warnings[0]!, /^1 operation\(s\) of \S+ do not count/, name);
  }
  // 자기 작업을 자기가 검사한 것은 규칙을 채우지 않는다.
  const own = await told(rust, "avcs.validate.run", { ops: [g.oids.base], ciActor: { id: "ai:b" }, checks });
  assert.ok(own.warnings.some((w) => /Nobody vouches for their own work/.test(w)), own.warnings.join());
});

test("허브와 주고받는 도구와 릴리스는 두 구현이 같게 답한다", async () => {
  const clean = join(scratch, "clean");
  await mkdir(clean);
  const repo = await Repo.init(clean);
  const intentOid = await repo.createIntent({ title: "t", owner: "human:h" });
  const sessionOid = await repo.startSession({ intentOid, actor: alice });
  const write = (path: string, more = {}): Promise<string> => repo.proposeFileWrite({ sessionOid, intentOid, actor: alice, path, content: `${path}\n`, declaredPurpose: "p", ...more });
  const first = await write("a.txt");
  await write("w.txt", { workspace: "topic" });
  const torn = join(scratch, "torn");
  await cp(clean, torn, { recursive: true });
  const other = await Repo.open(torn);
  for (const actor of [alice, bob]) {
    const blobOid = await other.putBlob(`${actor.id}\n`);
    await other.proposeOperation({ sessionOid, intentOid, actor, target: { entityKind: "file", entityId: "c.txt" }, body: { kind: "put_file", path: "c.txt", blobOid }, declaredPurpose: "p", causalDeps: [first] });
  }

  const sides = await Promise.all([0, 1].map(async (n) => {
    const [at, bad, hubDir, home] = ["clean", "torn", "hub", "home"].map((name) => join(scratch, `hub-${n}-${name}`)) as [string, string, string, string];
    await cp(clean, at, { recursive: true });
    await cp(torn, bad, { recursive: true });
    await mkdir(hubDir);
    await Repo.init(hubDir);
    const hub = await startHub({ repoDir: hubDir, port: 0, gated: false });
    const [bin, args] = n === 0 ? [RUST, ["mcp"]] : [process.execPath, ["--experimental-strip-types", TS, "mcp"]];
    return { at, bad, hub, server: await start(bin as string, args as string[], at, { AVCS_CONFIG_HOME: home, AVCS_ACTOR: "" }) };
  }));
  const seen = [new Map<string, string>(), new Map<string, string>()];
  const plain = (value: Json, n: number): Json => {
    if (typeof value === "string") {
      // Rust 는 허브가 보낸 글을 그렇다고 적는다.
      const said = /^the hub sent this text: (".*")$/s.exec(value);
      return (said ? JSON.parse(said[1]!) as string : value).replaceAll(sides[n]!.hub.url, "<hub>").replace(/\b(?:[a-z]+_[0-9a-f]{32}|[0-9a-f]{64})\b/g, (oid) => {
        if (!seen[n]!.has(oid)) seen[n]!.set(oid, `#${seen[n]!.size}`);
        return seen[n]!.get(oid)!;
      });
    }
    if (Array.isArray(value)) return value.map((v) => plain(v, n));
    if (value === null || typeof value !== "object") return value;
    // 허브가 찾은 충돌의 번호는 Rust 만 적는다. 표의 이름이 아닌 것은 Rust 가 넘기지 않는다.
    const added = ["createdAt", "decidedAt", ...("priorDecisions" in value ? ["id"] : []), ...(/^[\w.-]{1,128}$/.test(value.ticketId ?? "t") ? [] : ["ticketId"])];
    return Object.fromEntries(Object.keys(value).sort().filter((k) => !added.includes(k)).map((k) => [plain(k, n), plain(value[k], n)]));
  };
  const call = async (name: string, args: Json | ((n: number) => Json) = {}): Promise<Json> => {
    const answers = await Promise.all(sides.map(async ({ server }, n) => opened(await server.ask("tools/call", { name, arguments: typeof args === "function" ? args(n) : args }))));
    if (answers[1].isError) assert.deepEqual(failed(answers[0]), failed(answers[1]), `${name}: ${answers[0].value.error} / ${answers[1].value.error}`);
    else assert.deepEqual(plain(answers[0], 0), plain(answers[1], 1), name);
    return answers.map((a) => a.value);
  };
  const bad = (n: number): string => sides[n]!.bad;
  try {
    // 허브가 없을 때.
    for (const name of ["avcs.sync.pull", "avcs.sync.push"]) await call(name);
    const [here] = await call("avcs.sync.land", { by: alice.id, summary: "여기" });
    assert.deepEqual([here.landed, here.via, here.attempts], [true, "local", 1]);
    const [open] = await call("avcs.sync.land", (n: number) => ({ by: alice.id, cwd: bad(n) }));
    assert.equal(open.reason, "conflict", JSON.stringify(open));
    assert.ok(open.packet && open.conflicts.length > 0);

    for (const { at, bad, hub } of sides) for (const dir of [at, bad]) await (await Repo.open(dir)).addRemote("origin", hub.url);
    // 허브를 만들 때 생긴 것만 있다.
    await call("avcs.sync.pull", { dryRun: true });
    assert.ok((await call("avcs.sync.push", { as: "human:h" }))[0].pushed > 0);
    assert.equal((await call("avcs.sync.push", (n: number) => ({ hub: sides[n]!.hub.url })))[0].pushed, 0);
    // 허브에는 아직 head 가 없다.
    assert.equal((await call("avcs.sync.pull"))[0].converged, false);
    const [there] = await call("avcs.sync.land", { by: alice.id, workspace: "topic", maxAttempts: 2 });
    assert.deepEqual([there.landed, there.via], [true, "hub"]);
    assert.equal((await call("avcs.sync.pull"))[0].converged, true);

    const given = await call("avcs.integration.submit", { actor: alice, message: "보냄" });
    assert.equal(given[0].verdict, "advanced");
    // 바로 옮겨지면 답에 표의 이름이 없으니 허브의 ref 에서 찾는다.
    const tickets = await Promise.all(sides.map(async ({ hub }) => {
      const { refs } = await (await fetch(`${hub.url}/refs`)).json() as { refs: Record<string, string> };
      const found = Object.keys(refs).filter((name) => name.startsWith("integration:main:")).map((name) => name.slice("integration:main:".length));
      return Promise.all(found.map(async (ticketId) => ({ ticketId, at: (await (await fetch(`${hub.url}/integrations/${ticketId}`)).json() as Json).createdAt })));
    }));
    const last = tickets.map((all) => all.sort((a, b) => (a.at < b.at ? 1 : -1))[0]!.ticketId);
    const [told] = await call("avcs.integration.status", (n: number) => ({ ticketId: last[n] }));
    assert.equal(told.verdict, "advanced");
    await call("avcs.integration.status", { ticketId: "없는/표 ?", view: "x y" });
    const checkpoint = await call("avcs.checkpoint.create", {});
    await call("avcs.integration.submit", (n: number) => ({ actor: alice, checkpoint: checkpoint[n], ticketId: last[n] }));

    // 다른 저장소의 것이 허브에 오면 얼마나 올지 먼저 알 수 있다.
    await call("avcs.sync.push", (n: number) => ({ cwd: bad(n) }));
    const [would] = await call("avcs.sync.pull", { dryRun: true });
    assert.ok(would.pulled > 0 && would.dryRun);
    await call("avcs.sync.pull");
    const [torn] = await call("avcs.sync.land", (n: number) => ({ by: alice.id, cwd: bad(n) }));
    assert.equal(torn.reason, "conflict");
    // 충돌이 난 저장소에서 만든 체크포인트는 허브가 판정한다.
    await call("avcs.integration.submit", (n: number) => ({ actor: alice, cwd: bad(n) }));
    assert.equal((await call("avcs.release.cut", (n: number) => ({ cwd: bad(n) })))[0].released, false);
  } finally {
    await Promise.all(sides.map(({ hub }) => hub.close()));
  }
});

test("릴리스는 받은 서명자와 산출물을 그대로 적는다", async () => {
  const dir = join(scratch, "release");
  await mkdir(dir);
  const repo = await Repo.init(dir);
  const intentOid = await repo.createIntent({ title: "t", owner: "human:h" });
  const sessionOid = await repo.startSession({ intentOid, actor: alice });
  await repo.proposeFileWrite({ sessionOid, intentOid, actor: alice, path: "package.json", content: '{"dependencies":{"x":"1"}}', declaredPurpose: "p" });
  const servers = await both(dir, { AVCS_REPO: dir });
  const cut = async (args: Json): Promise<Json[]> => Promise.all(servers.map(async (s) => {
    const answer = opened(await s.ask("tools/call", { name: "avcs.release.cut", arguments: args })).value;
    assert.equal(answer.released, true, JSON.stringify(answer));
    const { checkpointOid, createdAt, oid, ...release } = await repo.store.get(answer.releaseOid) as Json;
    return { release, summary: (await repo.store.get(checkpointOid) as Json).summary };
  }));
  for (const args of [{}, { view: "main", summary: "1.0", signedBy: ["human:h"], artifacts: [{ type: "npm", ref: "x@1" }, { type: "image", ref: "y", digest: "sha256:0" }] }]) {
    const [r, t] = await cut(args);
    assert.deepEqual(r, t);
  }
});

test("멤버가 서명하지 않은 작업이 head 나 릴리스에서 빠지면 성공으로만 답하지 않는다", async () => {
  const g = await governed("landing");
  await g.op("others.txt", "ai:b", false);
  await g.op("none.txt", "ai:b", false, { workspace: "none" });
  const [rust] = await g.start();
  const by = "ai:lead";

  // 워크스페이스의 작업이 모두 세지 않으면 아무것도 착지시키지 않는다.
  const before = await g.count();
  const none = await told(rust, "avcs.sync.land", { by, workspace: "none" });
  assert.equal(none.isError, true);
  assert.match(none.value.error, /nothing was landed/);
  assert.equal(await g.count(), before);

  // 남의 것만 빠지면 알린다.
  const others = await told(rust, "avcs.sync.land", { by });
  assert.deepEqual([others.isError, others.value.landed, others.value.leftOut], [false, true, { own: 0, others: 1 }], JSON.stringify(others));
  assert.ok(others.warnings.some((w) => /^1 operation\(s\) of main do not count/.test(w)), others.warnings.join());

  // 자기 것이 빠지면 착지했다고 하지 않는다. 이름을 안 준 작업도 자기 것으로 센다.
  await g.op("own.txt", by, false);
  await g.op("unnamed.txt", "human:cli", false);
  const own = await told(rust, "avcs.sync.land", { by });
  assert.deepEqual([own.isError, own.value.landed, own.value.reason, own.value.leftOut], [false, false, "left_out", { own: 2, others: 1 }], JSON.stringify(own));
  assert.match(own.value.detail, /2 operation\(s\) of yours/);
  assert.deepEqual(await g.files(rust), ["base.txt"]);

  const release = await told(rust, "avcs.release.cut", {});
  assert.equal(release.value.released, true);
  assert.ok(release.warnings.some((w) => /^3 operation\(s\) of main do not count/.test(w)), release.warnings.join());

  // 허브로 보낼 때도 같다.
  const hubDir = join(scratch, "landing-hub");
  await mkdir(hubDir);
  await Repo.init(hubDir);
  const hub = await startHub({ repoDir: hubDir, port: 0, gated: false });
  try {
    await (await Repo.open(g.dirs[0])).addRemote("origin", hub.url);
    const there = await told(rust, "avcs.sync.land", { by });
    assert.deepEqual([there.value.landed, there.value.reason, there.value.via, there.value.leftOut], [false, "left_out", "hub", { own: 2, others: 1 }], JSON.stringify(there));
    const sent = await told(rust, "avcs.integration.submit", { actor: { id: "ai:b" } });
    // `ai:b` 의 것은 others.txt 이고, 이름 없는 것도 자기 것으로 센다.
    assert.deepEqual([sent.value.verdict, sent.value.leftOut], ["advanced", { own: 2, others: 1 }], JSON.stringify(sent));
    assert.ok(sent.warnings.some((w) => /do not count/.test(w)), sent.warnings.join());
  } finally {
    await hub.close();
  }
});

test("허브가 새로 만든 head 에 든 자기 작업은 빠졌다고 하지 않는다", async () => {
  const g = await governed("moved");
  const [rust] = await g.start({ AVCS_HUB_TOKEN: "secret-token", AVCS_HUB_TOKEN_ORIGIN: "" });
  /** 허브에 여러 번 접속해도 토큰을 보내지 않았다는 알림은 답마다 한 번이다. */
  const isToldOnce = (warnings: string[]): void => assert.equal(warnings.filter((w) => w.startsWith("the token in AVCS_HUB_TOKEN is not sent")).length, 1, warnings.join());
  const by = "ai:a";
  const hubDir = join(scratch, "moved-hub");
  await mkdir(hubDir);
  await Repo.init(hubDir);
  const hub = await startHub({ repoDir: hubDir, port: 0, gated: false });
  // 허브 앞에서 착지 직전에 끼어들고, 그 뒤로는 답하지 않게도 한다.
  let meanwhile: (() => Promise<void>) | undefined;
  let goesSilent = false;
  let isSilent = false;
  const front = createServer(async (req, res) => {
    const parts: Buffer[] = [];
    for await (const part of req) parts.push(part as Buffer);
    const isLanding = req.method === "POST" && req.url === "/integrate";
    if (isLanding) {
      await meanwhile?.();
      meanwhile = undefined;
    }
    if (isSilent) {
      res.writeHead(500).end();
      return;
    }
    const headers = Object.fromEntries(Object.entries(req.headers).filter(([k]) => !["host", "connection", "content-length", "transfer-encoding"].includes(k))) as Record<string, string>;
    const answer = await fetch(`${hub.url}${req.url}`, { method: req.method, headers, ...(parts.length > 0 ? { body: Buffer.concat(parts) } : {}) });
    const body = Buffer.from(await answer.arrayBuffer());
    if (isLanding && goesSilent) isSilent = true;
    res.writeHead(answer.status, { "content-type": answer.headers.get("content-type") ?? "application/json" }).end(body);
  });
  await new Promise<void>((done) => front.listen(0, "127.0.0.1", done));
  try {
    await (await Repo.open(g.dirs[0])).addRemote("origin", `http://127.0.0.1:${(front.address() as AddressInfo).port}`);
    const there = await Repo.open(hubDir);
    /** 허브에 온 모든 작업으로 체크포인트를 만든다. 서명 없는 것도 거기서는 센다. */
    const everything = async (): Promise<string> => there.createCheckpoint("main", "모두");
    const move = async (to: string): Promise<void> => there.store.setRef("head:main", to);
    const push = async (): Promise<void> => {
      const sent = await told(rust, "avcs.sync.push", { as: by });
      assert.equal(sent.isError, false, JSON.stringify(sent));
    };
    const isHere = async (oid: string): Promise<boolean> => (await Repo.open(g.dirs[0])).store.has(oid);
    const submit = async (): Promise<Awaited<ReturnType<typeof told>>> => told(rust, "avcs.integration.submit", { actor: { id: by } });

    // 자기 작업이 든 head 를 다른 이가 허브에 만들었고, 여기에는 아직 없다.
    await g.op("first.txt", by, false);
    await push();
    await move(await everything());
    await g.op("signed-1.txt", "ai:b", true);
    const sent = await submit();
    assert.deepEqual([sent.value.verdict, sent.value.leftOut], ["advanced", undefined], JSON.stringify(sent));
    assert.deepEqual(sent.warnings.filter((w) => /do not count/.test(w)), []);
    assert.ok(await isHere(sent.value.head));
    isToldOnce(sent.warnings);

    // 맞춘 뒤 착지하기 전에 head 가 옮겨져도 같다.
    await g.op("second.txt", by, false);
    await push();
    const second = await everything();
    await g.op("signed-2.txt", "ai:b", true);
    meanwhile = () => move(second);
    const landed = await told(rust, "avcs.sync.land", { by });
    assert.deepEqual([landed.value.landed, landed.value.via, landed.value.leftOut], [true, "hub", undefined], JSON.stringify(landed));
    assert.notEqual(landed.value.head, second);

    // 정말 빠진 것은 그런 head 에서도 알린다.
    await g.op("third.txt", by, false);
    await push();
    const third = await everything();
    await g.op("gone.txt", by, false);
    await g.op("signed-3.txt", "ai:b", true);
    meanwhile = () => move(third);
    const without = await told(rust, "avcs.sync.land", { by });
    assert.deepEqual([without.value.landed, without.value.reason, without.value.leftOut], [false, "left_out", { own: 1, others: 0 }], JSON.stringify(without));

    // 그 head 를 받지 못하면 든 것도 빠진 것도 모른다고 한다.
    await g.op("fourth.txt", by, false);
    await push();
    const fourth = await everything();
    await g.op("signed-4.txt", "ai:b", true);
    [meanwhile, goesSilent] = [() => move(fourth), true];
    const unknown = await told(rust, "avcs.sync.land", { by });
    assert.deepEqual([unknown.isError, unknown.value.landed, unknown.value.reason], [false, false, "unknown"], JSON.stringify(unknown));
    assert.deepEqual(Object.keys(unknown.value.leftOut), ["unknown"], JSON.stringify(unknown));
    assert.ok(unknown.warnings.some((w) => /is not known/.test(w)), unknown.warnings.join());
    assert.ok(unknown.warnings.some((w) => w.startsWith("the new head did not come: ")), unknown.warnings.join());
    isToldOnce(unknown.warnings);
  } finally {
    await new Promise((done) => {
      front.close(done);
      front.closeAllConnections();
    });
    await hub.close();
  }
});
