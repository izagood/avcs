// TS ↔ Rust CLI 비교 — 같은 저장소에서 같은 명령은 출력과 종료 코드가 같아야 한다.
//
// 다른 곳은 crates/README.md 의 「CLI」 표에 적는다.
import { after, test } from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { cp, mkdir, mkdtemp, readFile, readdir, realpath, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { computeOid } from "../../src/core/canonical.ts";
import { generateKeypair, signMessage } from "../../src/core/identity.ts";
import { Repo } from "../../src/api/repo.ts";
import type { Actor, AnyObject } from "../../src/objects/types.ts";

const RUST = process.env.AVCS_BIN ?? fileURLToPath(new URL("../../target/debug/avcs", import.meta.url));
const TS = fileURLToPath(new URL("../../src/cli.ts", import.meta.url));

// 시스템의 임시 폴더는 심볼릭 링크일 수 있다.
const scratch = await realpath(await mkdtemp(join(tmpdir(), "avcs-cross-cli-")));
after(() => rm(scratch, { recursive: true, force: true }));
let made = 0;
const fresh = (): string => join(scratch, String(made++));

type Ran = { out: string; err: string; code: number | null };
const run = (bin: string, args: string[], cwd: string): Ran => {
  const env = { ...process.env, AVCS_CONFIG_HOME: join(scratch, "home"), NODE_NO_WARNINGS: "1" };
  const r = spawnSync(bin, args, { cwd, env, encoding: "utf8" });
  return { out: r.stdout, err: r.stderr, code: r.status };
};
const ts = (args: string[], cwd: string): Ran => run(process.execPath, ["--experimental-strip-types", TS, ...args], cwd);
const rust = (args: string[], cwd: string): Ran => run(RUST, args, cwd);
/** 두 구현이 같은 답을 내는지 보고, 그 답을 돌려준다. */
const same = (args: string[], cwd: string): Ran => {
  const answer = rust(args, cwd);
  assert.deepEqual(answer, ts(args, cwd), args.join(" "));
  return answer;
};

const actor: Actor = { kind: "ai_agent", id: "ai:a" };
/** 작업 셋, 그중 하나를 되돌린 것, 라인 하나가 있는 저장소. */
async function sample(): Promise<{ dir: string; repo: Repo; ops: string[] }> {
  const dir = fresh();
  await mkdir(dir);
  const repo = await Repo.init(dir);
  const intentOid = await repo.createIntent({ title: "one", owner: "human:h" });
  const sessionOid = await repo.startSession({ intentOid, actor });
  const ops: string[] = [];
  for (const path of ["a.txt", "b/한글.txt", "c.txt"]) {
    const blobOid = await repo.putBlob(`${path}\n`);
    ops.push(await repo.proposeOperation({
      sessionOid, intentOid, actor, target: { entityKind: "file", entityId: path },
      body: { kind: "put_file", path, blobOid }, declaredPurpose: `add ${path} "x"`, causalDeps: ops.slice(-1),
    }));
  }
  await repo.store.put({ type: "undo", ops: [ops[2]!], actor, reason: "r", createdAt: "2026-01-01T00:00:00.000Z" } as unknown as AnyObject);
  await repo.createLine("rel/1");
  return { dir, repo, ops };
}

test("읽는 명령은 두 구현의 답이 같다", async () => {
  const { dir, repo } = await sample();
  assert.match(same(["log"], dir).out, /undone by/);
  assert.match(same(["lines"], dir).out, /rel\/1/);
  assert.match(same(["head"], dir).out, /not finalized/);
  await repo.store.setRef("head:main", "checkpoint_00000000000000000000000000000000");
  same(["head"], dir);
  same(["head", "rel/1"], dir);
  for (const oid of await repo.store.listOids()) assert.equal(same(["show", oid], dir).code, 0);
  assert.match(same(["fsck"], dir).out, /healthy/);
});

async function copyOf(dir: string): Promise<string> {
  const to = fresh();
  await cp(dir, to, { recursive: true });
  return to;
}
/** 저장소를 바꾸는 명령은 둘째가 할 일이 없으므로, 사본에서 한 번씩 돌린다. */
async function sameOnCopies(args: string[], dir: string): Promise<{ answer: Ran; rust: string; ts: string }> {
  const [a, b] = [await copyOf(dir), await copyOf(dir)];
  const answer = rust(args, a);
  assert.deepEqual(answer, ts(args, b), args.join(" "));
  return { answer, rust: a, ts: b };
}

test("뷰를 접는 명령은 두 구현의 답이 같다", async () => {
  const { dir, repo, ops } = await sample();
  const intentOid = await repo.createIntent({ title: "two", owner: "human:h" });
  const sessionOid = await repo.startSession({ intentOid, actor });
  const write = async (path: string, text: string, by: string, workspace?: string): Promise<string> => {
    const blobOid = await repo.putBlob(text);
    return repo.proposeOperation({
      sessionOid, intentOid, actor: { kind: "ai_agent", id: by }, target: { entityKind: "file", entityId: path },
      body: { kind: "edit_file", path, blobOid, baseBlobOid: await repo.putBlob("a.txt\n") }, declaredPurpose: `${by} 의 ${path}`,
      causalDeps: [ops[1]!], ...(workspace ? { workspace } : {}),
    });
  };
  await write("a.txt", "one\n", "ai:a");
  await write("a.txt", "two\n", "ai:b");
  await write("\u{1F600}.txt", "x\n", "ai:a", "topic");
  await write("\uFF21.txt", "x\n", "ai:a", "topic");

  assert.match(same(["conflicts"], dir).out, /ai:b/);
  same(["conflicts", "rel/1"], dir);
  same(["conflicts", "--workspace", "topic"], dir);
  same(["materialize"], dir);
  same(["materialize", "rel/1"], dir);
  same(["diff"], dir);
  same(["diff", "main", "rel/1"], dir);
  same(["diff", "rel/1", "main"], dir);
  same(["materialize", "none"], dir);
  assert.equal(rust(["metrics"], dir).code, 0);
  const status = (args: string[]): void => {
    const [r, t] = [rust(args, dir), ts(args, dir)];
    // 상태의 순서만 다를 수 있고, TS 는 아래에 겹침 경고를 붙인다.
    const parts = (x: Ran): unknown[] => {
      const lines = x.out.split("\ncontention (")[0]!.trimEnd().split("\n");
      return lines.map((l) => (l.startsWith("operations: ") ? JSON.parse(l.slice("operations: ".length)) : l));
    };
    assert.deepEqual([parts(r), r.err, r.code], [parts(t), t.err, t.code], args.join(" "));
  };
  for (const args of [[], ["main"], ["rel/1"], ["--workspace", "topic"]]) status(["status", ...args]);

  // git 브랜치가 범위를 정한다.
  const git = (...args: string[]): void => assert.equal(run("git", args, dir).code, 0, args.join(" "));
  git("init", "-q", "-b", "main");
  git("-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-q", "--allow-empty", "-m", "x");
  for (const branch of ["topic", "rel/1", "master"]) {
    git("checkout", "-q", "-b", branch);
    status(["status"]);
    same(["conflicts"], dir);
  }
  await repo.setTrunk("topic");
  status(["status"]);

  const indexed = await sameOnCopies(["reindex"], dir);
  for (const at of [indexed.rust, indexed.ts]) assert.match(same(["fsck"], at).out, /healthy/);
  const [a, b] = await Promise.all([indexed.rust, indexed.ts].map((d) => Repo.open(d)));
  const sorted = async (r: Repo): Promise<string[]> => (await r.store.readEntityIndex("file:a.txt")).sort();
  assert.deepEqual(await sorted(a!), await sorted(b!));
  assert.equal((await sorted(a!)).length, 3);
});

test("pack 과 trunk 는 저장소를 똑같이 바꾼다", async () => {
  const { dir } = await sample();
  const packed = await sameOnCopies(["pack"], dir);
  assert.match(packed.answer.out, /packed [1-9]/);
  for (const at of [packed.rust, packed.ts]) {
    same(["log"], at);
    assert.match(same(["fsck"], at).out, /healthy/);
  }
  same(["trunk"], dir);
  const set = await sameOnCopies(["trunk", "develop"], dir);
  const config = async (d: string): Promise<unknown> => JSON.parse(await readFile(join(d, ".avcs", "config.json"), "utf8"));
  assert.deepEqual(await config(set.rust), await config(set.ts));
  same(["trunk"], set.rust);
});

test("fsck 는 손상과 빠진 로그를 똑같이 알린다", async () => {
  const { dir, repo, ops } = await sample();
  await writeFile(join(dir, ".avcs", "oplog"), "");
  assert.equal(same(["fsck"], dir).code, 1);
  assert.match((await sameOnCopies(["fsck", "--rebuild"], dir)).answer.out, /repaired/);
  assert.equal(rust(["fsck", "--rebuild"], dir).code, 0);
  const hex = ops[0]!.slice("operation_".length);
  await writeFile(join(repo.store.root, "objects", hex.slice(0, 2), `${ops[0]}.json`), "{");
  const [r, t] = [rust(["fsck"], dir), ts(["fsck"], dir)];
  assert.deepEqual([r.code, t.code], [1, 1]);
  assert.ok(r.out.includes(ops[0]!) && t.out.includes(ops[0]!));
  // 손상된 저장소에서는 묶거나 색인을 바꾸지 않는다. 작업 로그는 채운다.
  await writeFile(join(dir, ".avcs", "oplog"), "");
  const loose = async (): Promise<string[]> => (await readdir(join(repo.store.root, "objects"), { recursive: true })).sort();
  const before = await loose();
  const stopped = rust(["pack"], dir);
  assert.equal(stopped.code, 1);
  assert.match(stopped.err, /nothing was packed.*logs were completed/);
  assert.deepEqual(await loose(), before);
  assert.notEqual(await readFile(join(dir, ".avcs", "oplog"), "utf8"), "");
  const index = await repo.store.readEntityIndex("file:a.txt");
  const kept = rust(["reindex"], dir);
  assert.equal(kept.code, 1);
  assert.match(kept.err, /index was left as it was/);
  assert.deepEqual(await repo.store.readEntityIndex("file:a.txt"), index);

  // root 키는 그래도 등록되고 빠진다.
  const key = fresh();
  await writeFile(key, generateKeypair().publicKey);
  const added = rust(["root", "add", key], dir);
  assert.equal(added.code, 1);
  assert.match(added.err, /root key is trusted nevertheless/);
  const listed = rust(["root", "ls"], dir).out;
  assert.match(listed, /\(1\)/);
  const view = rust(["status"], dir);
  assert.deepEqual([view.code, view.out], [1, ""]);
  assert.match(view.err, /no view was folded/);
  const removed = rust(["root", "rm", /[0-9a-f]{64}/.exec(listed)![0]], dir);
  assert.equal(removed.code, 1);
  assert.match(removed.err, /root key was removed nevertheless/);
  assert.match(rust(["root", "ls"], dir).out, /\(0\)/);
});

test("저장소에 든 글은 보이는 글자로만, 한 줄로 나온다", async () => {
  const { dir, repo, ops } = await sample();
  const odd = "\u001b[2J\u0007\u009b\u007f\r\n\t\u202e\u2028";
  const shown = String.raw`\u001b[2J\u0007\u009b\u007f\r\n\t\u202e\u2028`;
  const intentOid = await repo.createIntent({ title: "two", owner: "human:h" });
  const sessionOid = await repo.startSession({ intentOid, actor });
  const baseBlobOid = await repo.putBlob("a.txt\n");
  const write = async (path: string, by: string): Promise<string> => repo.proposeOperation({
    sessionOid, intentOid, actor: { kind: "ai_agent", id: `ai:${by}${odd}` }, target: { entityKind: "file", entityId: path },
    body: { kind: "edit_file", path, blobOid: await repo.putBlob(`${by}\n`), baseBlobOid }, declaredPurpose: `why${odd}${by}`,
    causalDeps: [ops[1]!],
  });
  const oid = await write("a.txt", "one");
  await write("a.txt", "two");
  await write(`p${odd}q`, "one");
  await write(`p${odd}q`, "two");
  await repo.createLine("rel/2");
  await write(`r${odd}s`, "one");

  const wanted: [string[], string[]][] = [
    [["log"], [`ai:one${shown}`, `file:p${shown}q`, `why${shown}one`]],
    [["conflicts"], [`ai:one${shown}`, `p${shown}q`, `why${shown}two`]],
    [["show", oid], [`ai:one`, `why`]],
    [["materialize"], [`r${shown}s`]],
    [["diff", "rel/2", "main"], [`r${shown}s`]],
    [["show", `x${odd}`], []],
    [["head", `x${odd}`], [`x${shown}: `]],
    [["materialize", `x${odd}`], []],
  ];
  for (const [args, parts] of wanted) {
    const { out, err } = rust(args, dir);
    for (const text of [out, err]) assert.doesNotMatch(text, /[^\P{Cc}\n]|[\u2028\u2029\u202a-\u202e\u2066-\u2069]/u, args.join(" "));
    for (const part of parts) assert.ok(out.includes(part), `${args.join(" ")}: ${part}`);
    if (args[0] === "head") assert.equal(out.trimEnd().split("\n").length, 1);
  }
  // 저장된 글이 줄을 늘리지 않는다.
  assert.equal(rust(["log"], dir).out.trimEnd().split("\n").length, 2 * (ops.length + 5));
  assert.deepEqual(JSON.parse(rust(["show", oid], dir).out), await repo.store.get(oid));
});

test("저장소가 없거나 잘못 부르면 똑같이 거절한다", async () => {
  const dir = fresh();
  await mkdir(dir);
  for (const args of [["head"], ["status"], ["conflicts"], ["materialize"], ["diff"], ["reindex"], ["lines"], ["trunk"], ["pack"], ["fsck"], ["show"], ["log"]]) same(args, dir);
  assert.equal(rust(["nonsense"], dir).code, ts(["nonsense"], dir).code);
  assert.equal(rust(["pack", "--help"], dir).code, 0);
  assert.equal(rust([], dir).code, ts([], dir).code);
  const later = rust(["blame", "a.txt"], dir);
  assert.equal(later.code, 1);
  assert.match(later.err, /not in the Rust version yet/);
});

test("root 키는 이 기기의 이 저장소에만 등록된다", async () => {
  const { dir, repo } = await sample();
  const [one, two] = [generateKeypair(), generateKeypair()];
  const [first, second] = [fresh(), fresh()];
  await writeFile(first, one.publicKey);
  await writeFile(second, two.publicKey);
  const member = generateKeypair();
  await repo.registerMembership({ actorId: "human:h", publicKey: member.publicKey, role: "admin", actorKind: "human", root: { keyId: "root", ...one } });

  // 멤버가 있는데 root 키가 없으면 알린다.
  assert.match(rust(["fsck"], dir).err, /trusts no root key/);
  assert.match(rust(["root", "ls"], dir).out, /\(0\)/);

  const unknown = rust(["status"], dir);
  assert.equal(unknown.code, 1);
  assert.match(unknown.err, /trusts no root key/);

  const added = rust(["root", "add", first], dir);
  assert.equal(added.code, 0, added.err);
  const [print] = /[0-9a-f]{64}/.exec(added.out)!;
  assert.match(rust(["root", "add", first], dir).out, /already trusting/);
  assert.ok(rust(["root", "ls"], dir).out.includes(print));
  assert.equal(rust(["fsck"], dir).err, "");
  // 멤버가 서명하지 않은 작업은 격리된다.
  assert.match(rust(["status"], dir).out, /"quarantined":3/);
  assert.match(rust(["root", "ls"], await copyOf(dir)).out, /\(0\)/, "다른 저장소에는 등록되지 않는다");

  // 저장소 안의 파일과 개인키는 받지 않는다.
  const inside = join(dir, ".avcs", "root.pem");
  await writeFile(inside, two.publicKey);
  assert.equal(rust(["root", "add", inside], dir).code, 1);
  const secret = fresh();
  await writeFile(secret, two.privateKey);
  const refused = rust(["root", "add", secret], dir);
  assert.equal(refused.code, 1);
  assert.ok(!refused.err.includes(two.privateKey.split("\n")[1]!));

  // 이 root 만 서명한 폐기가 있으면 그 root 를 빼지 않는다.
  const revoked = { type: "membership", actorId: "human:h", publicKey: member.publicKey, role: "admin", issuedBy: "root", createdAt: "2026-01-01T00:00:00.000Z", revokedAt: "2026-01-02T00:00:00.000Z" };
  const sig = { keyId: "root", alg: "ed25519", sig: signMessage(one.privateKey, computeOid("membership", revoked)) };
  await repo.store.put({ ...revoked, sig } as unknown as AnyObject);
  assert.equal(rust(["fsck"], dir).code, 0);
  assert.equal(rust(["root", "add", second], dir).code, 0);
  const kept = rust(["root", "rm", print], dir);
  assert.equal(kept.code, 1);
  assert.match(kept.err, /revocation/);
  assert.match(rust(["root", "ls"], dir).out, /\(2\)/);
  const forced = rust(["root", "rm", print, "--force"], dir);
  assert.equal(forced.code, 1, "확인되지 않는 폐기가 남으면 실패로 끝난다");
  assert.match(forced.out, /✗ 1 revocation/);
  assert.equal(rust(["fsck"], dir).code, 1);
  assert.match(rust(["root", "ls"], dir).out, /\(1\)/);

  // 할 일은 하지만, 알리고 실패로 끝난다.
  const commands = [["status"], ["conflicts"], ["materialize"], ["diff"], ["metrics"], ["pack"], ["reindex"]];
  for (const args of commands) {
    const told = rust(args, dir);
    assert.equal(told.code, 1, args.join(" "));
    assert.match(told.err, /1 revocation\(s\) here are not confirmed/, args.join(" "));
    if (args[0] !== "materialize") assert.notEqual(told.out, "", args.join(" "));
  }
  assert.equal(rust(["root", "add", first], dir).code, 0);
  for (const args of commands) {
    const fine = rust(args, dir);
    assert.deepEqual([fine.code, fine.err], [0, ""], args.join(" "));
  }
});
