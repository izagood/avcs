// 어느 서버에 무엇을 보내는지: 토큰을 쓸 주소, 서명에 적는 주소, redirect. 참조 구현에는 없다.
import { test, after } from "node:test";
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { createServer, type IncomingMessage, type Server } from "node:http";
import type { AddressInfo } from "node:net";
import { mkdir, mkdtemp, readFile, realpath, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { Repo } from "../../reference/src/api/repo.ts";
import { startHub } from "../../reference/src/hub/hubServer.ts";

const RUST = process.env.AVCS_BIN ?? fileURLToPath(new URL("../../target/debug/avcs", import.meta.url));
const scratch = await realpath(await mkdtemp(join(tmpdir(), "avcs-cross-address-")));
after(() => rm(scratch, { recursive: true, force: true }));
let made = 0;
const fresh = (): string => join(scratch, String(made++));

type Env = Record<string, string>;
type Ran = { out: string; err: string; code: number | null };
/** 허브가 이 프로세스에 있으므로 기다리는 동안 멈추지 않는다. */
const avcs = (args: string[], cwd: string, home: string, more: Env = {}): Promise<Ran> => {
  const env = {
    ...process.env, AVCS_CONFIG_HOME: home, AVCS_AUTO_KEY: "", AVCS_ACTOR: "", AVCS_AUTHOR: "", AVCS_HUB_TOKEN: "", AVCS_HUB_TOKEN_ORIGIN: "",
    CLAUDE_CODE_SESSION_ID: "", GIT_CONFIG_GLOBAL: "/dev/null", GIT_CONFIG_NOSYSTEM: "1", ...more,
  };
  const child = spawn(RUST, args, { cwd, env, stdio: ["ignore", "pipe", "pipe"], timeout: 60_000 });
  const ran: Ran = { out: "", err: "", code: null };
  child.stdout.on("data", (part) => (ran.out += part));
  child.stderr.on("data", (part) => (ran.err += part));
  return new Promise((done) => child.on("close", (code) => done({ ...ran, code })));
};
const ok = (ran: Ran): Ran => {
  assert.equal(ran.code, 0, ran.err);
  return ran;
};
async function sample(home: string): Promise<string> {
  const dir = fresh();
  await mkdir(dir);
  ok(await avcs(["init"], dir, home));
  await writeFile(join(dir, "a.txt"), "1\n");
  return dir;
}

const TOKEN = "secret-token";
const kindOf = (request: IncomingMessage): string => (request.headers.authorization ?? "none").split(" ")[0]!;
const listen = async (server: Server): Promise<string> => {
  await new Promise<void>((done) => server.listen(0, "127.0.0.1", done));
  return `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
};
/** MCP 도구 하나를 부르고 그 답을 글로 준다. */
async function tool(name: string, dir: string, home: string): Promise<string> {
  const env = { ...process.env, AVCS_CONFIG_HOME: home, AVCS_ACTOR: "", AVCS_HUB_TOKEN: "", AVCS_HUB_TOKEN_ORIGIN: "", AVCS_MCP_WATCH_MS: "0" };
  const child = spawn(RUST, ["mcp"], { cwd: dir, env, stdio: ["pipe", "pipe", "ignore"], timeout: 60_000 });
  const send = (message: object): void => void child.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", ...message })}\n`);
  send({ id: "a", method: "initialize", params: { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: "t", version: "0" } } });
  send({ method: "notifications/initialized" });
  send({ id: "b", method: "tools/call", params: { name, arguments: {} } });
  let said = "";
  for await (const part of child.stdout) {
    said += part;
    const answer = said.split("\n").slice(0, -1).find((line) => JSON.parse(line).id === "b");
    if (answer) return child.kill("SIGKILL"), answer;
  }
  throw new Error(`${name}: ${said}`);
}
/** 온 요청을 적고 `takes` 에 있는 자격만 받아 진짜 허브에 넘기는 서버. */
async function between(takes: () => string[]) {
  const hubDir = fresh();
  await Repo.init(hubDir);
  const hub = await startHub({ repoDir: hubDir, port: 0, gated: false });
  const seen: { kind: string; header: string }[] = [];
  const server = createServer(async (request, response) => {
    const parts: Buffer[] = [];
    for await (const part of request) parts.push(part as Buffer);
    seen.push({ kind: kindOf(request), header: request.headers.authorization ?? "" });
    if (!takes().includes(kindOf(request))) return void response.writeHead(401, { "content-type": "application/json" }).end('{"error":"who"}');
    const answer = await fetch(new URL(request.url!, hub.url), { method: request.method!, headers: { "content-type": "application/json" }, ...(parts.length > 0 && { body: Buffer.concat(parts) }) });
    response.writeHead(answer.status, { "content-type": "application/json" }).end(Buffer.from(await answer.arrayBuffer()));
  });
  const url = await listen(server);
  const kinds = (): string[] => [...new Set(seen.splice(0).map((s) => s.kind))].sort();
  const close = async (): Promise<void> => {
    server.close();
    await hub.close();
  };
  return { url, seen, kinds, close };
}

test("토큰은 AVCS_HUB_TOKEN_ORIGIN 의 서버에만 보낸다", async () => {
  const home = fresh();
  const dir = await sample(home);
  let takes = ["none", "Bearer", "AVCS-Sig"];
  const hub = await between(() => takes);
  const to = (origin: string): Env => ({ AVCS_HUB_TOKEN: TOKEN, AVCS_HUB_TOKEN_ORIGIN: origin });
  const elsewhere = to("https://Other:443");
  const NOT_SENT = /the token in AVCS_HUB_TOKEN is not sent, as it is for https:\/\/other and this is http:\/\/127\.0\.0\.1:\d+\n/g;
  try {
    for (const origin of [hub.url, hub.url.replace("http", "HTTP"), "", "  "]) {
      const { err } = ok(await avcs(["pull", hub.url], dir, home, to(origin)));
      assert.doesNotMatch(err, NOT_SENT);
      assert.deepEqual(hub.kinds(), ["Bearer"], origin);
    }
    // 키가 없으면 자격 없이 읽고, 한 번만 알린다.
    for (const args of [["pull", hub.url], ["clone", hub.url, fresh()]]) {
      const { err } = ok(await avcs(args, dir, home, elsewhere));
      assert.equal(err.match(NOT_SENT)?.length, 1, err);
      assert.deepEqual(hub.kinds(), ["none"]);
    }
    // 서버가 자격을 요구하면 두 주소를 보여 주고 멈춘다.
    takes = ["Bearer"];
    const refused = await avcs(["pull", hub.url], dir, home, elsewhere);
    assert.equal(refused.code, 1);
    assert.match(refused.err, /error: GET \/\w+: 401 who — the token was not sent, as it is for https:\/\/other and this is http:\/\/127/);
    assert.equal(hub.seen.length, 1);
    assert.deepEqual(hub.kinds(), ["none"]);
    // 저장소에 적힌 것은 토큰의 주소가 되지 않는다.
    takes = ["none", "Bearer", "AVCS-Sig"];
    const config = join(dir, ".avcs", "config.json");
    const kept = JSON.parse(await readFile(config, "utf8").catch(() => "{}"));
    await writeFile(config, JSON.stringify({ ...kept, AVCS_HUB_TOKEN_ORIGIN: hub.url, hubTokenOrigin: hub.url, tokenOrigin: hub.url }));
    ok(await avcs(["remote", "add", "origin", hub.url], dir, home));
    ok(await avcs(["sync"], dir, home, elsewhere));
    assert.deepEqual(hub.kinds(), ["none"]);
    // 저절로 만든 키가 있으면 처음부터 서명한다.
    ok(await avcs(["commit", "-m", "m"], dir, home));
    for (const args of [["pull", hub.url], ["push", hub.url]]) {
      ok(await avcs(args, dir, home, elsewhere));
      assert.ok(hub.seen.every((s) => s.header.includes(` origin="${hub.url}", osig="`)));
      assert.deepEqual(hub.kinds(), ["AVCS-Sig"]);
    }
  } finally {
    await hub.close();
  }
});

test("읽을 수 없는 주소로는 요청을 보내지 않는다", async () => {
  const home = fresh();
  const dir = await sample(home);
  const hub = await between(() => ["none", "Bearer"]);
  try {
    for (const more of ["/a", "/", "?a=1", "#a", ";x"]) {
      const { code, err } = await avcs(["pull", hub.url], dir, home, { AVCS_HUB_TOKEN: TOKEN, AVCS_HUB_TOKEN_ORIGIN: hub.url + more });
      assert.equal(code, 1, more);
      assert.match(err, /AVCS_HUB_TOKEN_ORIGIN has to be a server and nothing else, such as https:\/\/host or https:\/\/host:8420/);
    }
    const named = { AVCS_HUB_TOKEN: TOKEN, AVCS_HUB_TOKEN_ORIGIN: hub.url.replace("//", "//user:hidden@") };
    const { code, err } = await avcs(["pull", hub.url], dir, home, named);
    assert.equal(code, 1);
    assert.doesNotMatch(err, /hidden/);
    for (const url of [`${hub.url};x`, `${hub.url}0000`, "http://127.0.0.1:", "http://127.0.0.1:0"]) {
      const ran = await avcs(["pull", url], dir, home);
      assert.equal(ran.code, 1, url);
      assert.match(ran.err, /its port has to be a number from 1 to 65535/);
    }
    assert.deepEqual(hub.kinds(), []);
  } finally {
    await hub.close();
  }
});

test("redirect 를 따라가지 않고 첫 번째에서 멈춘다", async () => {
  const home = fresh();
  const dir = await sample(home);
  let status = 0;
  let asked = 0;
  let reached = 0;
  const other = createServer((_, response) => (reached++, void response.end("{}")));
  const there = await listen(other);
  let knows = false;
  const pointing = createServer((request, response) => knows && request.url === "/version" ? void response.end('{"events":true}') : (asked++, void response.writeHead(status, { location: `${there.replace("//", "//user:hidden@")}/x` }).end()));
  const url = await listen(pointing);
  try {
    ok(await avcs(["remote", "add", "origin", url], dir, home));
    const remotes = await readFile(join(dir, ".avcs", "remotes.json"), "utf8");
    const stops = async (args: string[], more?: Env): Promise<void> => {
      asked = 0;
      const { code, err } = await avcs(args, dir, home, more);
      assert.equal(code, 1, args.join(" "));
      assert.ok(err.includes(`: ${status}: the hub points to ${there},`), err);
      assert.doesNotMatch(err, /hidden|secret-token/);
      assert.equal(asked, 1, args.join(" "));
    };
    for (status of [301, 302, 303, 307, 308]) await stops(["pull", url], { AVCS_HUB_TOKEN: TOKEN, AVCS_HUB_TOKEN_ORIGIN: url });
    ok(await avcs(["commit", "-m", "m"], dir, home));
    for (status of [301, 302, 303, 307, 308]) await stops(["push", url]);
    // 지켜보기도 다시 묻지 않고 끝난다.
    for (const args of [["sync"], ["sync", "--watch"], ["land", "-m", "m"], ["submit"]]) await stops(args);
    // 지켜보는 도중에 받아도 그렇다.
    knows = true;
    await stops(["sync", "--watch"]);
    knows = false;
    for (const name of ["avcs.sync.pull", "avcs.sync.push"]) {
      asked = 0;
      assert.ok((await tool(name, dir, home)).includes(`: ${status}: the hub points to ${there},`), name);
      assert.equal(asked, 1, name);
    }
    assert.equal(await readFile(join(dir, ".avcs", "remotes.json"), "utf8"), remotes);
    assert.equal(reached, 0);
  } finally {
    pointing.close();
    other.close();
  }
});
