// 더 새 avcs 가 있어야 확인할 수 있는 기록을 받았을 때 CLI 가 하는 말. 참조 구현에는 이런 기록이 없다.
import { after, test } from "node:test";
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { mkdir, mkdtemp, readFile, realpath, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const RUST = process.env.AVCS_BIN ?? fileURLToPath(new URL("../../target/debug/avcs", import.meta.url));
const scratch = await realpath(await mkdtemp(join(tmpdir(), "avcs-cross-newer-")));
after(() => rm(scratch, { recursive: true, force: true }));
let made = 0;

type Ran = { out: string; err: string; code: number | null };
/** 허브가 이 프로세스에 있으므로 기다리는 동안 멈추지 않는다. */
const avcs = (args: string[], cwd: string): Promise<Ran> => {
  const env = { ...process.env, AVCS_CONFIG_HOME: join(scratch, "home"), AVCS_ACTOR: "", AVCS_HUB_TOKEN: "", AVCS_HUB_TOKEN_ORIGIN: "" };
  const child = spawn(RUST, args, { cwd, env, stdio: ["ignore", "pipe", "pipe"], timeout: 60_000 });
  const ran: Ran = { out: "", err: "", code: null };
  child.stdout.on("data", (part) => (ran.out += part));
  child.stderr.on("data", (part) => (ran.err += part));
  return new Promise((done) => child.on("close", (code) => done({ ...ran, code })));
};

type Made = { oid: string; sig: string };
// 이 시험을 위해 만든 서버 키의 기록이다. 첫째는 이 버전이 모르는 `x` 를 요구하지만 서명이 맞아 저장되고, 둘째는 첫째의
// 키로 서명해 더 새 버전만 확인할 수 있다. 셋째는 다른 키의 맞는 기록이다.
const [first, newer, right] = [
  {"by":null,"createdAt":"2026-12-29T00:00:00.000Z","must":["x"],"nonce":"a56145270ce6b3bebd1dd012b7394867","oid":"server_key_6195d00a5733a4384eed26abbb6c1ea9","prev":null,"publicKey":"-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEAzx7/qYdYJXG8hsSktR8hOX7Mw2wB3ByQOczi99/lFF8=\n-----END PUBLIC KEY-----\n","repoId":"a56145270ce6b3bebd1dd012b7394867","serverKeyOid":null,"sig":"aZ7/6LZX/giOPKLjiP7Di6V5yKMVW1zN65/frce6krfDDZG05SFtSdJ5IFiS64g0KU7IGBlMdBXmiq5nx6hBBQ==","step":"first","type":"server_key","uses":["commit"]},
  {"by":null,"createdAt":"2026-12-29T00:00:00.000Z","nonce":"a56145270ce6b3bebd1dd012b7394867","oid":"server_key_666e608f9757b65b6ef600ed11b961b3","prev":"server_key_6195d00a5733a4384eed26abbb6c1ea9","publicKey":"-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEAzx7/qYdYJXG8hsSktR8hOX7Mw2wB3ByQOczi99/lFF8=\n-----END PUBLIC KEY-----\n","refs":{"commit_11111111111111111111111111111111":"1111111111111111111111111111111111111111111111111111111111111111","server_key_6195d00a5733a4384eed26abbb6c1ea9":"6195d00a5733a4384eed26abbb6c1ea9d61c561665db8ab5e19232fc42d34b99"},"repoId":"a56145270ce6b3bebd1dd012b7394867","serverKeyOid":"server_key_6195d00a5733a4384eed26abbb6c1ea9","sig":"u++QjFfBTRFHTk8EnPmsrqvPBo97bC0HyCSa6B4DQGgH/JBMb5iFTFF9jHixc2JrLZGZN//svHS8enTAZgXdAQ==","step":"switch","throughCommit":{"digest":"1111111111111111111111111111111111111111111111111111111111111111","oid":"commit_11111111111111111111111111111111"},"type":"server_key","uses":["commit"]},
  {"by":null,"createdAt":"2026-12-29T00:00:00.000Z","nonce":"a56145270ce6b3bebd1dd012b7394867","oid":"server_key_d3a18102b4fbda60deed93c645994ea7","prev":null,"publicKey":"-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEA5dffficlcLCtAMKY2TKVkYISeGkIJ3ajEaRnITCS5Yw=\n-----END PUBLIC KEY-----\n","repoId":"a56145270ce6b3bebd1dd012b7394867","serverKeyOid":null,"sig":"3QTfMYNxekP+vGj4W0zgvEkKgIvGccEwIKjAHLQ3RZBVtb2wj+4qel9wNg6STrde6IxCLzIvLkMYZL45m8nnAA==","step":"first","type":"server_key","uses":["commit"]},
] as unknown as [Made, Made, Made];

const place = (dir: string, { oid }: Made): string => join(dir, ".avcs/objects", oid.split("_").at(-1)!.slice(0, 2), `${oid}.json`);
/** 보지 않고 넣는다. */
async function plant(dir: string, record: Made): Promise<void> {
  await mkdir(join(place(dir, record), ".."), { recursive: true });
  await writeFile(place(dir, record), JSON.stringify(record));
}
async function repo(...records: Made[]): Promise<string> {
  const dir = join(scratch, String(made++));
  await mkdir(dir);
  const ran = await avcs(["init"], dir);
  assert.equal(ran.code, 0, ran.err);
  for (const record of records) await plant(dir, record);
  return dir;
}

test("더 새 avcs 가 필요한 기록은 허브에서 받을 때마다 알리고 다시 청한다", async () => {
  const all = [first, newer, right];
  const asked: string[][] = [];
  const server = createServer(async (request, answer) => {
    let body = "";
    for await (const part of request) body += part;
    const url = new URL(request.url!, "http://h");
    const say = (said: object): void => void answer.end(JSON.stringify(said));
    switch (url.pathname) {
      case "/version": return say({ batch: true, batchMaxBytes: 100_000 });
      // 커서 뒤의 것만 댄다.
      case "/sync": return say({ oids: all.slice(Number(url.searchParams.get("since"))).map((r) => r.oid), cursor: all.length });
      case "/objects/fetch": {
        const { oids } = JSON.parse(body) as { oids: string[] };
        asked.push(oids);
        return say({ objects: all.filter((r) => oids.includes(r.oid)), truncated: false });
      }
      case "/refs": return say({ refs: {} });
      case "/landed": return say({ landed: [] });
      default: answer.statusCode = 404; return say({});
    }
  });
  await new Promise<void>((done) => server.listen(0, "127.0.0.1", done));
  try {
    const url = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
    const dir = await repo();
    for (const pulled of [2, 0]) {
      const ran = await avcs(["pull", url], dir);
      assert.equal(ran.out, `pulled ${pulled} object(s) from hub ${url}\n`);
      assert.match(ran.err, /^avcs: 1 record\(s\) from the hub were not stored: it takes a newer avcs .* update avcs, then pull again; if this is the newest one already, ask an admin of the hub\n$/);
      assert.equal(ran.code, 0);
    }
    assert.deepEqual(asked.at(-1), [newer.oid]);
  } finally {
    server.close();
    server.closeAllConnections();
  }
});

test("더 새 avcs 가 필요한 기록은 다른 저장소에서 받을 때도 알린다", async () => {
  const [from, to] = [await repo(first, newer, right), await repo()];
  for (const pulled of [/^pulled [1-9]\d* object\(s\)\n$/, /^pulled 0 object\(s\)\n$/]) {
    const ran = await avcs(["pull", from], to);
    assert.match(ran.out, pulled);
    assert.match(ran.err, /^avcs: 1 record\(s\) in .* were not taken: it takes a newer avcs .* update avcs, then pull again; if this is the newest one already, ask an admin of the hub that they came from\n$/);
    assert.equal(ran.code, 1);
  }
});

test("다른 저장소에서 나은 사본으로 바꾼 수를 새로 받은 수와 따로 알린다", async () => {
  const from = await repo(right);
  const to = await repo({ ...right, sig: newer.sig });
  for (const said of [/^pulled \d+ object\(s\), replaced 1 with a better copy\n$/, /^pulled 0 object\(s\)\n$/]) {
    const ran = await avcs(["pull", from], to);
    assert.match(ran.out, said);
    assert.deepEqual([ran.err, ran.code], ["", 0]);
  }
  assert.ok((await readFile(place(to, right))).includes(right.sig));
});
