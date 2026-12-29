// TS ↔ Rust CLI 비교 — 같은 저장소에서 같은 명령은 출력과 종료 코드가 같아야 한다.
//
// 다른 곳은 crates/README.md 의 「CLI」 표에 적는다.
import { after, test } from "node:test";
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { existsSync } from "node:fs";
import { chmod, cp, mkdir, mkdtemp, readFile, readdir, realpath, rm, stat, symlink, utimes, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { basename, dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { computeOid } from "../../reference/src/core/canonical.ts";
import { generateKeypair, signMessage, verifyMessage } from "../../reference/src/core/identity.ts";
import { Repo } from "../../reference/src/api/repo.ts";
import { redactedStub } from "../../reference/src/store/applyRedactions.ts";
import type { Actor, AnyObject, Intent, Operation } from "../../reference/src/objects/types.ts";

const RUST = process.env.AVCS_BIN ?? fileURLToPath(new URL("../../target/debug/avcs", import.meta.url));
const TS = fileURLToPath(new URL("../../reference/src/cli.ts", import.meta.url));

// 시스템의 임시 폴더는 심볼릭 링크일 수 있다.
const scratch = await realpath(await mkdtemp(join(tmpdir(), "avcs-cross-cli-")));
after(() => rm(scratch, { recursive: true, force: true }));
let made = 0;
const fresh = (): string => join(scratch, String(made++));

type Ran = { out: string; err: string; code: number | null };
const run = (bin: string, args: string[], cwd: string, more: Record<string, string> = {}): Ran => {
  const env = { ...process.env, AVCS_CONFIG_HOME: join(scratch, "home"), NODE_NO_WARNINGS: "1", ...more };
  const r = spawnSync(bin, args, { cwd, env, encoding: "utf8" });
  return { out: r.stdout, err: r.stderr, code: r.status };
};
const ts = (args: string[], cwd: string, more?: Record<string, string>): Ran => run(process.execPath, ["--experimental-strip-types", TS, ...args], cwd, more);
const rust = (args: string[], cwd: string, more?: Record<string, string>): Ran => run(RUST, args, cwd, more);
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
  const later = rust(["serve"], dir);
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

/** 구현마다 저장소의 사본과 설정 폴더를 따로 두고 같은 명령을 차례로 돌려, 답과 남은 저장소를 견준다. */
async function pair(dir: string): Promise<{ same: (args: string[], more?: Record<string, string>) => Ran; rust: string; ts: string; homes: string[] }> {
  const [r, t] = [await copyOf(dir), await copyOf(dir)];
  const homes = [fresh(), fresh()];
  const even = (x: Ran, at: string, home: string): Ran => {
    const text = (s: string): string => s.replaceAll(at, "<repo>").replaceAll(home, "<home>").replace(/\b(decision|checkpoint)_[0-9a-f]{32}/g, "$1_…");
    return { out: text(x.out), err: text(x.err), code: x.code };
  };
  const both = (args: string[], more: Record<string, string> = {}): Ran => {
    const answer = even(rust(args, r, { AVCS_CONFIG_HOME: homes[0]!, ...more }), r, homes[0]!);
    assert.deepEqual(answer, even(ts(args, t, { AVCS_CONFIG_HOME: homes[1]!, ...more }), t, homes[1]!), args.join(" "));
    return answer;
  };
  return { same: both, rust: r, ts: t, homes };
}
const json = async (...path: string[]): Promise<Record<string, unknown>> => JSON.parse(await readFile(join(...path), "utf8"));
/** a.txt 를 두고 다투는 두 작업을 더한다. */
async function contested(sample: { dir: string; repo: Repo; ops: string[] }, write: { by: string; signWith?: { keyId: string; privateKey: string } }[]): Promise<string[]> {
  const { repo, ops } = sample;
  const intentOid = await repo.createIntent({ title: "two", owner: "human:h" });
  const sessionOid = await repo.startSession({ intentOid, actor });
  const baseBlobOid = await repo.putBlob("a.txt\n");
  const made: string[] = [];
  for (const { by, signWith } of write) {
    made.push(await repo.proposeOperation({
      sessionOid, intentOid, actor: { kind: "ai_agent", id: by }, target: { entityKind: "file", entityId: "a.txt" },
      body: { kind: "edit_file", path: "a.txt", blobOid: await repo.putBlob(`${by}\n`), baseBlobOid }, declaredPurpose: `${by} 의 까닭`,
      causalDeps: ops.slice(1, 2), ...(signWith ? { signWith } : {}),
    }));
  }
  return made;
}

test("init 은 같은 저장소를 만든다", async () => {
  const base = fresh();
  await mkdir(join(base, "src"), { recursive: true });
  await writeFile(join(base, "src", "a.txt"), "a");
  await writeFile(join(base, "b.log"), "b");
  const both = await pair(base);
  const shape = async (at: string): Promise<unknown> => {
    const files = (await readdir(join(at, ".avcs"), { recursive: true })).filter((f) => !f.startsWith("objects") && !/log$/.test(f)).sort();
    const store = (await Repo.open(at)).store;
    const refs = await Promise.all(["policy", "view:main"].map(async (n) => {
      const { oid: _, createdAt: __, ...rest } = await store.get((await store.getRef(n))!) as unknown as Json;
      return rest;
    }));
    return { files, refs, config: await json(at, ".avcs", "config.json"), ignore: await readFile(join(at, ".avcs", ".gitignore"), "utf8") };
  };
  type Json = Record<string, unknown>;
  const alike = async (): Promise<void> => assert.deepEqual(await shape(both.rust), await shape(both.ts));
  assert.match(both.same(["init"]).out, /2 file\(s\) present/);
  await alike();
  // 다시 해도 있던 것은 그대로다.
  const policy = await (await Repo.open(both.rust)).store.getRef("policy");
  both.same(["init", "--mode", "committed"]);
  await alike();
  assert.equal(await (await Repo.open(both.rust)).store.getRef("policy"), policy);
  assert.match(both.same(["init", "sub/dir"]).out, /sub\/dir\/\.avcs/);

  // git 이 무시하는 파일은 세지 않고, 원격의 기본 브랜치를 trunk 로 삼는다.
  const git = (dir: string, ...args: string[]): void => assert.equal(run("git", ["-c", "user.name=t", "-c", "user.email=t@example.com", ...args], dir).code, 0, args.join(" "));
  const inGit = await copyOf(base);
  git(inGit, "init", "-q", "-b", "main");
  await writeFile(join(inGit, ".gitignore"), "*.log\n");
  git(inGit, "add", ".");
  git(inGit, "commit", "-q", "-m", "x");
  git(inGit, "symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/develop");
  const two = await pair(inGit);
  const made = two.same(["init", "--no-hooks"]);
  assert.match(made.out, /detected trunk: develop[^]*2 file\(s\)/);
  assert.match(rust(["init"], await copyOf(inGit)).out, /installed git hooks \(pre-commit, /);
  // 연결된 작업 폴더에는 따로 만들지 않는다.
  const linked = fresh();
  git(two.rust, "worktree", "add", "-q", linked);
  const refused = rust(["init"], linked);
  assert.equal(refused.code, 1);
  assert.deepEqual(refused, ts(["init"], linked));
  assert.equal(rust(["init", "--force"], linked).code, 0);
});

test("손상된 저장소에는 아무것도 저장하지 않는다", async () => {
  const s = await sample();
  await contested(s, [{ by: "ai:a" }, { by: "ai:b" }]);
  const home = { AVCS_CONFIG_HOME: fresh() };
  assert.equal(rust(["key", "provision", "human:h"], s.dir, home).code, 0);
  const id = /● (\S+)/.exec(rust(["conflicts"], s.dir).out)![1]!;
  const hex = s.ops[2]!.slice("operation_".length);
  await writeFile(join(s.repo.store.root, "objects", hex.slice(0, 2), `${s.ops[2]}.json`), "{");
  await rm(join(s.repo.store.root, "refs"), { recursive: true });
  await mkdir(join(s.repo.store.root, "refs"));
  const before = (await s.repo.store.listOids()).sort();
  const writes = [["init"], ["checkpoint"], ["decide", id, "--choose", "operation_"], ["commit", "-m", "x"], ["commit", "-m", "x", "--line", "new"], ["import", "."]];
  await writeFile(join(s.dir, "new.txt"), "new");
  for (const args of writes) {
    const stopped = rust(args, s.dir, home);
    assert.equal(stopped.code, 1, args[0]);
    assert.match(stopped.err, /damaged or may have lost/, args[0]);
    assert.deepEqual((await s.repo.store.listOids()).sort(), before, args[0]);
  }
  assert.deepEqual(await readdir(join(s.repo.store.root, "refs")), []);
});

test("config 는 두 구현이 같다", async () => {
  const both = await pair((await sample()).dir);
  for (const args of [[], ["user.name", "하나"], ["User.Name"], ["email", "h@example.invalid"], ["actor", "human:h"], [], ["actor", "--unset"], ["actor"], ["name", "--x"], ["nope"]]) both.same(["config", ...args]);
  assert.deepEqual(await json(both.rust, ".avcs", "config.json"), await json(both.ts, ".avcs", "config.json"));
  await writeFile(join(both.rust, ".avcs", "config.json"), "{");
  assert.equal(rust(["config", "actor", "human:k"], both.rust).code, 1);
  assert.equal(await readFile(join(both.rust, ".avcs", "config.json"), "utf8"), "{");
});

test("key 는 두 구현이 같다", async () => {
  const both = await pair((await sample()).dir);
  const mode = async (...path: string[]): Promise<number> => (await stat(join(...path))).mode & 0o777;
  both.same(["key"]);
  assert.match(both.same(["key", "provision", "human:h"]).out, /provisioned/);
  assert.match(both.same(["key", "provision", "human:h"]).out, /unchanged/);
  both.same(["key", "provision", "x", "--kind", "ci_bot"]);
  both.same(["key", "ls"]);
  for (const args of [["provision"], ["import", "none"], ["nope"]]) assert.equal(both.same(["key", ...args]).code, 1);
  assert.match(rust(["key", "import"], both.rust).err, /usage: .*--force/);
  for (const [at, home] of [[both.rust, both.homes[0]!], [both.ts, both.homes[1]!]] as const) {
    const [file, listed] = [await json(home, "private", "x.json"), await json(at, ".avcs", "keys", "x.json")];
    assert.deepEqual([file.actorId, file.actorKind, listed.actorId, listed.keyId, listed.actorKind], ["x", "ci_bot", "x", "x", "ci_bot"]);
    // 서로의 키를 읽는다.
    const sig = signMessage(file.privateKey as string, "m");
    assert.ok(verifyMessage(listed.publicKey as string, "m", sig));
  }
  const [file, dir] = [await mode(both.homes[0]!, "private", "x.json"), await mode(both.homes[0]!, "private")];
  if (process.platform !== "win32") assert.deepEqual([file, dir], [0o600, 0o700]);
  assert.equal(rust(["key", "provision", "a/b"], both.rust).code, 1);
  assert.equal(rust(["key", "provision", "human:z", "--kind", "nope"], both.rust).code, 1);
  assert.ok(!(await readdir(join(both.rust, ".avcs", "keys"))).some((f) => /^(a|human:z)/.test(f)));

  // 가져오기. 저장소에 다른 키가 있으면 provision 은 멈춘다.
  const [one, other] = [generateKeypair(), generateKeypair()];
  const [first, second] = [fresh(), fresh()];
  await writeFile(first, JSON.stringify({ actorId: "ai:i", privateKey: one.privateKey }));
  await writeFile(second, JSON.stringify({ actorId: "ai:i", privateKey: other.privateKey, actorKind: "ai_agent" }));
  both.same(["key", "import", first]);
  const before = await mode(both.rust, ".avcs");
  assert.match(both.same(["key", "import", second, "--repo"]).err, /DIFFERENT public key/);
  assert.equal(await mode(both.rust, ".avcs"), before);
  assert.match(rust(["key", "provision", "ai:i"], both.rust, { AVCS_CONFIG_HOME: both.homes[0]! }).err, /holds another one/);
  // 저장소에서 가져오기
  const from = await pair((await sample()).dir);
  from.same(["key", "import", both.rust]);
  from.same(["key", "import", both.rust, "--as", "nobody"]);
  await writeFile(join(both.rust, ".avcs", "private", "ai:j.json"), JSON.stringify({ actorId: "ai:j", privateKey: one.privateKey }));
  assert.match(from.same(["key", "import", both.rust]).err, /say which one/);
  from.same(["key", "import", both.rust, "--as", "ai:j"]);
  await writeFile(first, "x");
  from.same(["key", "import", first]);
  await writeFile(first, "{}");
  from.same(["key", "import", first]);
  const bad = "not a key";
  await writeFile(first, JSON.stringify({ actorId: "ai:k", privateKey: bad }));
  const refused = rust(["key", "import", first], from.rust);
  assert.equal(refused.code, 1);
  assert.ok(!refused.err.includes(bad));
  for (const secret of [one, other]) assert.ok(!rust(["key", "ls"], both.rust).out.includes(secret.privateKey.split("\n")[1]!));
});

test("decide 는 똑같이 거절하고 똑같이 정한다", async () => {
  const s = await sample();
  const [a, b] = await contested(s, [{ by: "ai:a" }, { by: "ai:b" }]);
  const both = await pair(s.dir);
  const id = /● (\S+)/.exec(both.same(["conflicts"]).out)![1]!;
  assert.match(both.same(["decide"]).err, /^error: usage[^\n]*\n {2}run/);
  assert.match(both.same(["decide", "none"]).err, /no open conflict/);
  assert.match(both.same(["decide", id]).err, /no actor identity/);
  assert.match(both.same(["decide", id, "--as", "human:h"]).err, /no local signing key/);
  // 저장소에만 있는 키는 key import 한 번으로 이어진다.
  const key = generateKeypair();
  for (const at of [both.rust, both.ts]) {
    await mkdir(join(at, ".avcs", "private"));
    await writeFile(join(at, ".avcs", "private", "human:h.json"), JSON.stringify({ actorId: "human:h", privateKey: key.privateKey }));
  }
  both.same(["key", "import", ".avcs/private/human:h.json"]);
  assert.match(both.same(["decide", id]).err, /^error: --choose is required/);
  for (const args of [["--choose"], ["--choose", "operation_"], ["--choose", "x"], ["--view", "rel/1"], ["--workspace"], ["--as"]]) assert.equal(both.same(["decide", id, ...args]).code, 1);
  assert.equal((await s.repo.store.listOids("decision")).length, 0);

  assert.match(both.same(["decide", id, "--choose", a!.slice(0, 30)]).out, /settled by human:h[^]*chose {2}ai:a[^]*reject ai:b/);
  const decisions = await Promise.all([both.rust, both.ts].map(async (at) => {
    const store = (await Repo.open(at)).store;
    const oids = await store.listOids("decision");
    assert.equal(oids.length, 1);
    const { oid, createdAt: _, sig, ...rest } = await store.get(oids[0]!) as unknown as { oid: string; createdAt: string; sig: { sig: string } };
    assert.ok(verifyMessage(key.publicKey, oid, sig.sig));
    return rest as Record<string, unknown>;
  }));
  assert.deepEqual(decisions[0], decisions[1]);
  assert.deepEqual([decisions[0]!.chosenOps, decisions[0]!.rejectedOps], [[a], [b]]);
  assert.match(both.same(["conflicts"]).out, /no open conflicts/);
  assert.match(both.same(["decide", id]).err, /no open conflict[^]*\(none/);
});

test("checkpoint 는 같은 상태를 적는다", async () => {
  const s = await sample();
  const both = await pair(s.dir);
  const latest = async (at: string, view = "main"): Promise<Record<string, unknown>> => {
    const store = (await Repo.open(at)).store;
    const { oid: _, createdAt: __, viewOid: ___, ...rest } = await store.get((await store.getRef(`checkpoint:${view}:latest`))!) as unknown as Record<string, unknown>;
    return rest;
  };
  assert.match(both.same(["checkpoint", "main", "-m", "첫 번째"]).out, /^checkpoint_/);
  assert.deepEqual(await latest(both.rust), await latest(both.ts));
  assert.deepEqual([(await latest(both.rust)).summary, (await latest(both.rust)).status], ["첫 번째", "verified"]);
  both.same(["checkpoint", "rel/1"]);
  assert.deepEqual(await latest(both.rust, "rel/1"), await latest(both.ts, "rel/1"));
  assert.equal(both.same(["checkpoint", "none"]).code, 1);
  await contested(s, [{ by: "ai:a" }, { by: "ai:b" }]);
  const draft = rust(["checkpoint"], s.dir);
  assert.equal(draft.code, 0);
  assert.match(draft.err, /is a draft/);
});

test("효력이 없을 결정은 쓰지 않는다", async () => {
  const s = await sample();
  const root = { keyId: "root", ...generateKeypair() };
  const people = { "ai:a": "proposer", "ai:b": "proposer", "human:r": "reviewer", "human:gone": "reviewer" } as const;
  const home = { AVCS_CONFIG_HOME: fresh() };
  const keys: Record<string, { publicKey: string; privateKey: string }> = {};
  for (const [actorId, role] of Object.entries(people)) {
    keys[actorId] = generateKeypair();
    await s.repo.registerMembership({ actorId, publicKey: keys[actorId].publicKey, role, actorKind: "ai_agent", root });
  }
  const gone = { type: "membership", actorId: "human:gone", publicKey: keys["human:gone"]!.publicKey, role: "reviewer", issuedBy: "root", createdAt: "2026-01-01T00:00:00.000Z", revokedAt: "2026-01-02T00:00:00.000Z" };
  await s.repo.store.put({ ...gone, sig: { keyId: "root", alg: "ed25519", sig: signMessage(root.privateKey, computeOid("membership", gone)) } } as unknown as AnyObject);
  const signed = (by: string) => ({ by, signWith: { keyId: by, privateKey: keys[by]!.privateKey } });
  const [a] = await contested({ ...s, ops: [] }, [signed("ai:a"), signed("ai:b")]);
  const at = async (id: string, privateKey: string): Promise<void> => {
    const file = fresh();
    await writeFile(file, JSON.stringify({ actorId: id, privateKey }));
    assert.equal(rust(["key", "import", file], s.dir, home).code, 0);
  };
  for (const [id, key] of Object.entries(keys)) await at(id, key.privateKey);
  await at("human:stranger", generateKeypair().privateKey);

  // root 키가 없으면 누가 정할 수 있는지 모른다.
  for (const args of [["decide", "x"], ["checkpoint"]]) {
    const before = (await s.repo.store.listOids()).length;
    const unknown = rust(args, s.dir, home);
    assert.equal(unknown.code, 1);
    assert.match(unknown.err, /trusts no root key/);
    assert.equal((await s.repo.store.listOids()).length, before);
  }
  const file = fresh();
  await writeFile(file, root.publicKey);
  assert.equal(rust(["root", "add", file], s.dir, home).code, 0);
  const id = /● (\S+)/.exec(rust(["conflicts"], s.dir, home).out)![1]!;
  for (const who of ["ai:a", "human:gone", "human:stranger"]) {
    const refused = rust(["decide", id, "--choose", a!, "--as", who], s.dir, home);
    assert.deepEqual([refused.code, refused.out], [1, ""], who);
    assert.match(refused.err, /nothing was decided: .*reviewer/, who);
  }
  assert.deepEqual(await s.repo.store.listOids("decision"), []);
  const made = rust(["decide", id, "--choose", a!, "--as", "human:r"], s.dir, home);
  assert.equal(made.code, 0, made.err);
  assert.match(rust(["conflicts"], s.dir, home).out, /no open conflicts/);
});

test("checkout 과 materialize --out 은 두 구현이 같은 파일을 쓴다", async () => {
  const { dir, repo } = await sample();
  const files = async (at: string): Promise<Record<string, string>> => {
    const all: Record<string, string> = {};
    for (const e of await readdir(at, { recursive: true, withFileTypes: true })) {
      const path = join(e.parentPath, e.name);
      if (e.isFile() && !path.includes("/.avcs/")) all[path.slice(at.length)] = await readFile(path, "utf8");
    }
    return all;
  };
  const record = async (at: string): Promise<unknown> => JSON.parse(await readFile(join(at, ".avcs/projection.json"), "utf8"));
  const first = await sameOnCopies(["checkout"], dir);
  assert.match(first.answer.out, /checked out 3 file/);
  assert.deepEqual(await files(first.rust), await files(first.ts));
  assert.deepEqual(await record(first.rust), await record(first.ts));
  await sameOnCopies(["checkout", "rel/1"], dir);

  const out = await sameOnCopies(["materialize", "--out", "out"], dir);
  assert.equal(Object.keys(await files(join(out.rust, "out"))).length, 4); // 파일 셋과 표지
  assert.deepEqual(await files(join(out.rust, "out")), await files(join(out.ts, "out")));
  assert.equal(rust(["materialize", "--out", "."], dir).code, 1);

  // 한 도구가 푼 것을 다른 도구가 이어서 바꾼다.
  await cp(join(first.ts, ".avcs/projection.json"), join(dir, ".avcs/projection.json"));
  for (const [path, text] of Object.entries(await files(first.ts))) {
    await mkdir(join(dir, path, ".."), { recursive: true });
    await writeFile(join(dir, path), text);
  }
  const intentOid = await repo.createIntent({ title: "two", owner: "human:h" });
  const sessionOid = await repo.startSession({ intentOid, actor });
  const blobOid = await repo.putBlob("new\n");
  await repo.proposeOperation({
    sessionOid, intentOid, actor, target: { entityKind: "file", entityId: "a.txt" },
    body: { kind: "put_file", path: "a.txt", blobOid }, declaredPurpose: "p",
    causalDeps: (await repo.materialize()).headOps,
  });
  const next = await sameOnCopies(["checkout"], dir);
  assert.equal(await readFile(join(next.rust, "a.txt"), "utf8"), "new\n");
  assert.deepEqual(await record(next.rust), await record(next.ts));
});

test("checkout 은 커밋하지 않은 변경을 덮지 않는다", async () => {
  const { dir } = await sample();
  await writeFile(join(dir, "a.txt"), "mine");
  const refused = rust(["checkout"], dir);
  assert.equal(refused.code, 1);
  assert.match(refused.err, /not committed\n {2}a\.txt\n.*--force/);
  assert.equal(await readFile(join(dir, "a.txt"), "utf8"), "mine");
  assert.equal(rust(["checkout", "--force"], dir).code, 0);
  assert.equal(await readFile(join(dir, "a.txt"), "utf8"), "a.txt\n");
});

test("commit 과 import 는 두 구현이 같은 작업을 쓴다", async () => {
  const { dir } = await sample();
  assert.equal(rust(["checkout"], dir).code, 0);
  const long = Array.from({ length: 20 }, (_, n) => `line ${n}\n`).join("");
  await writeFile(join(dir, "long.txt"), long);
  await writeFile(join(dir, ".avcsignore"), "node_modules/\n*.log\n");
  await mkdir(join(dir, "node_modules"));
  await writeFile(join(dir, "node_modules/x"), "x");
  await writeFile(join(dir, "y.log"), "x");

  /** 작업이 말하는 것. 시각과 그것에 딸린 oid 는 빼고 견준다. */
  const said = async (at: string): Promise<unknown> => {
    const repo = await Repo.open(at);
    const ops = await repo.store.collect<Operation>("operation");
    const parts = ops.map((o) => {
      const { oid: _o, sig: _s, createdAt: _c, sessionOid: _e, intentOid: _i, causalDeps, ...rest } = o;
      return { ...rest, deps: causalDeps.length };
    });
    const intents = (await repo.store.collect<Intent>("intent")).map((i) => [i.title, i.owner]).sort();
    return { ops: parts.sort((a, b) => (JSON.stringify(a) < JSON.stringify(b) ? -1 : 1)), intents, tree: (await repo.materialize()).treeHash };
  };
  const both = async (args: string[], from: string): Promise<{ answer: Ran; rust: string }> => {
    const ran = await sameOnCopies(args, from);
    assert.deepEqual(await said(ran.rust), await said(ran.ts), args.join(" "));
    return ran;
  };
  const first = await both(["commit", "-m", "하나"], dir);
  assert.match(first.answer.out, /A long\.txt\ncommitted 1 change/);
  assert.match((await both(["commit", "-m", "없음"], first.rust)).answer.out, /nothing to commit/);

  const at = first.rust;
  await writeFile(join(at, "a.txt"), "edited\n");
  await writeFile(join(at, "moved.txt"), `${long}more\n`);
  await rm(join(at, "long.txt"));
  await rm(join(at, "c.txt"));
  await writeFile(join(at, "bin"), Buffer.from([0, 1, 255]));
  const second = await both(["commit", "-m", "둘", "--author", "human:h"], at);
  assert.match(second.answer.out, /A bin\n {2}M a\.txt\n {2}D c\.txt\n {2}R long\.txt -> moved\.txt\ncommitted 5 change/);

  // 라인을 함께 만든다. 다른 뷰의 이름은 쓰지 않는다.
  await writeFile(join(second.rust, "a.txt"), "on a line\n");
  for (const args of [["commit"], ["commit", "-m", "x", "--intent", "intent_1"]]) assert.equal(rust(args, second.rust).code, 1);
  const line = await both(["commit", "-m", "셋", "--line", "rel/2"], second.rust);
  assert.match(line.answer.out, /into line rel\/2/);
  await (await Repo.open(second.rust)).createView("mine", { includeStatuses: ["accepted"] });
  assert.match(rust(["commit", "-m", "x", "--line", "mine"], second.rust).err, /name already: mine/);

  const source = fresh();
  await mkdir(join(source, "src"), { recursive: true });
  for (const path of ["a.txt", "src/n.txt"]) await writeFile(join(source, path), "imported\n");
  const [r, t] = [await copyOf(dir), await copyOf(dir)];
  const [ofRust, ofTs] = [rust(["import", source], r), ts(["import", source], t)];
  assert.deepEqual([ofRust.out, ofRust.code], [ofTs.out, ofTs.code]);
  assert.match(ofRust.err, /deleted from the base view/);
  assert.deepEqual(await said(r), await said(t));
});

test("checkout --at 은 체크포인트의 파일을 쓴다", async () => {
  const { dir } = await sample();
  const at = rust(["checkpoint", "main", "-m", "cp"], dir).out.trim();
  assert.equal(rust(["checkout"], dir).code, 0);
  await writeFile(join(dir, "a.txt"), "later\n");
  assert.equal(rust(["commit", "-m", "later"], dir).code, 0);
  const { answer, rust: r, ts: t } = await sameOnCopies(["checkout", "--at", at], dir);
  assert.match(answer.out, /from main at checkpoint_/);
  for (const copy of [r, t]) assert.equal(await readFile(join(copy, "a.txt"), "utf8"), "a.txt\n");
  assert.equal(rust(["checkout", "--at"], dir).code, 1);
  assert.equal(rust(["checkout", "--at", "checkpoint_0"], dir).code, 1);
  assert.equal(rust(["checkout", "rel/1", "--at", at], dir).code, 1);
  assert.equal(await readFile(join(dir, "a.txt"), "utf8"), "later\n");
});

test("commit 은 git 의 브랜치와 무시 규칙을 따른다", async () => {
  const dir = (await sample()).dir;
  const git = (...args: string[]): string => {
    const ran = run("git", ["-c", "user.name=t", "-c", "user.email=t@example.com", ...args], dir);
    assert.equal(ran.code, 0, `${args.join(" ")}: ${ran.err}`);
    return ran.out.trim();
  };
  git("init", "-q", "-b", "main");
  assert.equal(rust(["checkout"], dir).code, 0);
  await writeFile(join(dir, ".gitignore"), ".avcs/\nout/\n*.tmp\n");
  await writeFile(join(dir, "trunk.txt"), "trunk\n");
  git("add", "-A");
  git("commit", "-q", "-m", "trunk");
  git("checkout", "-q", "-b", "topic");
  await mkdir(join(dir, "out"));
  for (const path of ["out/x", "x.tmp", "topic.txt"]) await writeFile(join(dir, path), "topic\n");

  const [r, t] = [await copyOf(dir), await copyOf(dir)];
  const [ofRust, ofTs] = [rust(["commit", "-m", "topic"], r), ts(["commit", "-m", "topic"], t)];
  assert.deepEqual([ofRust.out, ofRust.code], [ofTs.out, ofTs.code], ofRust.err);
  assert.match(ofRust.out, /^ {2}A topic\.txt\ncommitted 1 change\(s\) into workspace topic/);
  assert.match(ofRust.err, /base caught up to trunk/);
  for (const copy of [r, t]) {
    const repo = await Repo.open(copy);
    assert.deepEqual([...(await repo.materialize()).tree.keys()].sort(), [".gitignore", "a.txt", "b/한글.txt", "c.txt", "trunk.txt"]);
    assert.ok(await repo.gitCheckpoint(git("rev-parse", "main")));
  }
  await writeFile(join(r, "topic.txt"), "again\n");
  const again = rust(["commit", "-m", "again"], r);
  assert.deepEqual([again.code, /caught up/.test(again.err)], [0, false]);
});

test("trunk 를 담을 때는 지워진 내용의 파일만 뺀다", async () => {
  const { dir, repo } = await sample();
  const git = (cwd: string, ...args: string[]): string => {
    const ran = run("git", ["-c", "user.name=t", "-c", "user.email=t@example.com", ...args], cwd);
    assert.equal(ran.code, 0, `${args.join(" ")}: ${ran.err}`);
    return ran.out.trim();
  };
  git(dir, "init", "-q", "-b", "main");
  assert.equal(rust(["checkout"], dir).code, 0);
  // 뷰에 있던 파일 하나와, 뷰가 모르는 파일 하나.
  for (const path of ["a.txt", "new.txt"]) await writeFile(join(dir, path), "a.txt\n");
  await writeFile(join(dir, ".gitignore"), ".avcs/\n");
  await writeFile(join(dir, "trunk.txt"), "trunk\n");
  git(dir, "add", "-A");
  git(dir, "commit", "-q", "-m", "trunk");
  git(dir, "checkout", "-q", "-b", "topic");
  const blobOid = await repo.putBlob("a.txt\n");
  const redactionOid = await repo.store.put({ type: "redaction", blobOid, sha256: "0", length: 6, reason: "r", by: "human:h", createdAt: "2026-01-01T00:00:00.000Z" } as unknown as AnyObject);
  await repo.store.overwriteAt(blobOid, redactedStub("r", redactionOid));

  // 작업 폴더에 있으면 거절한다.
  await writeFile(join(dir, "topic.txt"), "topic\n");
  const refused = rust(["commit", "-m", "topic"], await copyOf(dir));
  assert.deepEqual([refused.code, refused.out], [1, ""]);
  assert.match(refused.err, /nothing was committed: the content of a\.txt/);

  // 하나는 고치고 하나는 지웠다.
  await writeFile(join(dir, "a.txt"), "fixed\n");
  await rm(join(dir, "new.txt"));
  const [r, t] = [await copyOf(dir), await copyOf(dir)];
  const [ofRust, ofTs] = [rust(["commit", "-m", "topic"], r), ts(["commit", "-m", "topic"], t)];
  assert.deepEqual([ofRust.code, ofTs.code], [0, 0], ofRust.err + ofTs.err);
  assert.match(ofRust.err, /2 file\(s\) of trunk \w+ were left out of the base view, .*: a\.txt, new\.txt\n/);
  assert.match(ofRust.out, /^ {2}A topic\.txt\n {2}M a\.txt\ncommitted 2 change\(s\) into workspace topic/);
  const base = async (at: string): Promise<string[]> => [...(await (await Repo.open(at)).materialize()).tree.keys()].sort();
  const all = [".gitignore", "a.txt", "b/한글.txt", "c.txt", "trunk.txt"];
  assert.deepEqual(await base(r), all);
  // TS 는 빼지 않고, 내용이 지워진 채로 뷰에 넣는다.
  assert.deepEqual(await base(t), [...all, "new.txt"].sort());
  assert.ok(await (await Repo.open(r)).gitCheckpoint(git(dir, "rev-parse", "main")));

  // 다음부터는 다시 담지도 알리지도 않는다.
  await writeFile(join(r, "topic.txt"), "again\n");
  const again = rust(["commit", "-m", "again"], r);
  assert.deepEqual([again.code, /trunk/.test(again.err)], [0, false], again.err);
});

/** `safe.bareRepository` 를 모르는 git 이 있는 환경. 받지 못한 부름은 `missed` 에 적힌다. */
const oldGit = async (): Promise<{ env: Record<string, string>; missed: string }> => {
  const dir = fresh();
  await mkdir(dir);
  const missed = join(dir, "missed");
  const script = `#!/bin/sh
[ "$1 $2" = "-c safe.bareRepository=explicit" ] || { echo "$*" >> "$MISSED"; exit 1; }
shift 2
PATH="$REAL_PATH" exec git "$@"
`;
  await writeFile(join(dir, "git"), script, { mode: 0o755 });
  const path = process.env.PATH ?? "";
  return { env: { PATH: `${dir}:${path}`, REAL_PATH: path, MISSED: missed }, missed };
};
const gitOk = (cwd: string, ...args: string[]): void => {
  const ran = run("git", ["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "protocol.file.allow=always", ...args], cwd);
  assert.equal(ran.code, 0, `${args.join(" ")}: ${ran.err}`);
};
/** `topic` 브랜치에 커밋이 하나 있고 `out` 을 무시하는 git 저장소. */
const gitRepo = async (): Promise<string> => {
  const work = fresh();
  await mkdir(join(work, "sub"), { recursive: true });
  gitOk(work, "init", "-q", "-b", "topic");
  await writeFile(join(work, ".gitignore"), "out\n.avcs/\n");
  await writeFile(join(work, "sub/kept"), "1\n");
  gitOk(work, "add", "-A");
  gitOk(work, "commit", "-q", "-m", "one");
  return work;
};

test("commit 과 import 는 .git 이 있는 폴더만 git 저장소로 본다", async () => {
  const old = await oldGit();
  for (const env of [{}, old.env]) {
    const work = await gitRepo();
    // 어느 폴더 때문인지 알린다.
    const names = async (err: string, dir: string): Promise<void> =>
      assert.ok(err.includes(`git does not tell which files it ignores: ${await realpath(dir)} has a HEAD`), err);
    // 이름에 `:` 이 있어도 같다.
    for (const bare of [fresh(), `${fresh()}:x`]) {
      gitOk(work, "clone", "-q", "--bare", ".", bare);
      // `.git` 이 저장소가 아니면 그 위도 저장소로 보지 않는다.
      const [deep, broken] = [join(bare, "deep"), join(bare, "broken")];
      await mkdir(deep);
      await mkdir(join(broken, ".git/refs"), { recursive: true });
      await writeFile(join(broken, ".git/HEAD"), "x\n");
      for (const dir of [bare, deep]) {
        assert.equal(rust(["init"], dir, env).code, 0);
        await writeFile(join(dir, "file"), "1\n");
        const done = rust(["commit", "-m", "x"], dir, env);
        assert.deepEqual([done.code, /into base view as/.test(done.out)], [0, true], done.out + done.err);
      }
      assert.equal(rust(["init"], broken, env).code, 0);
      const refused = rust(["commit", "-m", "x"], broken, env);
      assert.deepEqual([refused.code, refused.out], [1, ""]);
      if (bare.includes(":")) await names(refused.err, bare);
    }

    // git 저장소 안에 있으면 무시하는 파일을 알 수 없으니 담지 않는다.
    gitOk(work, "clone", "-q", "--bare", ".", "sub/bare");
    await mkdir(join(work, "sub/bare/deep/er"), { recursive: true });
    await writeFile(join(work, "sub/bare/deep/er/file"), "1\n");
    // 다른 저장소의 것을 함께 쓰는 폴더도 그렇다.
    await mkdir(join(work, "sub/shared"));
    await symlink("refs/heads/topic", join(work, "sub/shared/HEAD"));
    await writeFile(join(work, "sub/shared/commondir"), "../bare\n");
    assert.equal(rust(["init"], work, env).code, 0);
    for (const [from, other] of [
      ["sub/bare", "sub/bare"],
      ["sub/bare/deep/er", "sub/bare"],
      ["sub/shared", "sub/shared"],
    ] as const) {
      const refused = rust(["import", from], work, env);
      assert.deepEqual([refused.code, refused.out], [1, ""], from);
      await names(refused.err, join(work, other));
    }
    await writeFile(join(work, "HEAD"), "1\n");
    await mkdir(join(work, "refs"));
    const refused = rust(["commit", "-m", "x"], work, env);
    assert.deepEqual([refused.code, refused.out], [1, ""]);
    await names(refused.err, work);
  }
  assert.equal(existsSync(old.missed), false);
});

test("git 의 여러 작업 폴더에서 브랜치와 무시 규칙을 따른다", async () => {
  const old = await oldGit();
  for (const env of [{}, old.env]) {
    const work = await gitRepo();
    const [linked, bare, outer, colon] = [fresh(), fresh(), await gitRepo(), join(fresh(), "a:b", "work")];
    gitOk(work, "clone", "-q", ".", colon);
    gitOk(colon, "remote", "remove", "origin");
    gitOk(work, "worktree", "add", "-q", "-b", "linked", linked);
    gitOk(work, "clone", "-q", "--bare", ".", bare);
    gitOk(bare, "worktree", "add", "-q", "-b", "inside", "tree");
    gitOk(outer, "submodule", "--quiet", "add", work, "module");
    gitOk(join(outer, "module"), "checkout", "-q", "-b", "module");
    // git 은 빈 `.git` 을 지나친다.
    await mkdir(join(outer, "sub/empty/.git"), { recursive: true });
    for (const [dir, branch] of [
      [work, "topic"],
      [join(work, "sub"), "topic"],
      [colon, "topic"],
      [linked, "linked"],
      [join(linked, "sub"), "linked"],
      [join(bare, "tree"), "inside"],
      [join(outer, "module/sub"), "module"],
      [join(outer, "sub/empty"), "topic"],
    ] as const) {
      assert.equal(rust(["init", "--force"], dir, env).code, 0, dir);
      for (const name of ["new", "out"]) await writeFile(join(dir, name), "1\n");
      const done = rust(["commit", "-m", "x"], dir, env);
      assert.equal(done.code, 0, done.err);
      assert.match(done.out, new RegExp(`into workspace ${branch}`), dir);
      assert.deepEqual([/ A new\n/.test(done.out), / A out\n/.test(done.out)], [true, false], done.out);
      await rm(join(dir, ".avcs"), { recursive: true });
    }
    // 환경이 저장소를 정해 주면 그것을 쓴다.
    const named = fresh();
    await mkdir(named);
    assert.equal(rust(["init"], named, env).code, 0);
    await writeFile(join(named, "new"), "1\n");
    const done = rust(["commit", "-m", "x"], named, { ...env, GIT_DIR: join(work, ".git") });
    assert.match(done.out, /into workspace topic/, done.err);
  }
  assert.equal(existsSync(old.missed), false);
});

test("workspace 는 두 구현이 같은 파일을 쓰고 같게 합친다", async () => {
  const { dir, repo, ops } = await sample();
  assert.match(same(["workspace", "list"], dir).out, /no workspaces/);
  const intentOid = await repo.createIntent({ title: "two", owner: "human:h" });
  const sessionOid = await repo.startSession({ intentOid, actor });
  const write = async (path: string, workspace: string): Promise<string> => repo.proposeOperation({
    sessionOid, intentOid, actor, target: { entityKind: "file", entityId: path },
    body: { kind: "put_file", path, blobOid: await repo.putBlob(`${workspace}\n`) }, declaredPurpose: "p", causalDeps: [ops[1]!], workspace,
  });
  await write("a.txt", "topic");
  await write("d/new.txt", "topic");
  await write("e.txt", "\u{1F600}");
  await write("e.txt", "\uFF21");
  for (const args of [[], ["none"], ["land"], ["project"], ["land", "--x"]]) assert.equal(same(["workspace", ...args], dir).code, 1);
  assert.equal(same(["workspace", "list"], dir).out.match(/in flight/g)?.length, 3);

  // 다른 폴더에: 있던 것은 두고, 뷰의 파일을 더한다.
  const { answer, rust: r, ts: t } = await sameOnCopies(["workspace", "project", "topic", "--out", "out"], dir);
  assert.match(answer.out, /over main: 4 file/);
  for (const at of [r, t]) {
    assert.equal(await readFile(join(at, "out/a.txt"), "utf8"), "topic\n");
    assert.equal(await readFile(join(at, "out/d/new.txt"), "utf8"), "topic\n");
  }
  await writeFile(join(r, "out/built"), "mine\n");
  assert.equal(rust(["workspace", "project", "topic", "--out", "out"], r).code, 0);
  assert.equal(await readFile(join(r, "out/built"), "utf8"), "mine\n");
  await writeFile(join(r, "out/a.txt"), "mine\n");
  const kept = rust(["workspace", "project", "topic", "--out", "out"], r);
  assert.equal(kept.code, 1);
  assert.match(kept.err, /not committed\n {2}a\.txt/);
  assert.equal(await readFile(join(r, "out/a.txt"), "utf8"), "mine\n");
  assert.equal(rust(["workspace", "project", "topic", "--out", "out", "--force"], r).code, 0);
  assert.equal(await readFile(join(r, "out/a.txt"), "utf8"), "topic\n");
  // 여기에: 앞의 checkout 이 쓴 것을 대신한다.
  assert.equal(rust(["workspace", "project", "topic"], r).code, 0);
  assert.equal(rust(["checkout"], r).code, 0);
  await assert.rejects(stat(join(r, "d/new.txt")));

  const landed = await sameOnCopies(["workspace", "land", "topic"], dir);
  for (const at of [landed.rust, landed.ts]) {
    assert.match(same(["workspace", "list"], at).out, /^landed {5}topic$/m);
    assert.match(same(["materialize"], at).out, /d\/new\.txt/);
    assert.equal(same(["workspace", "land", "topic"], at).code, 0);
  }
  const none = rust(["workspace", "land", "typo"], landed.rust);
  assert.equal(none.code, 1);
  assert.match(none.err, /nothing was landed/);
  assert.doesNotMatch(rust(["workspace", "list"], landed.rust).out, /typo/);

  // 트렁크가 라인이면 그 위에 놓는다.
  await repo.setTrunk("rel/1");
  assert.match((await sameOnCopies(["workspace", "project", "topic", "--out", "out"], dir)).answer.out, /over rel\/1/);
  assert.match((await sameOnCopies(["workspace", "project", "topic", "--out", "out", "--view", "main"], dir)).answer.out, /over main/);
});

test("worktree 는 다른 작업 폴더의 저장소를 가리킨다", async () => {
  const { dir } = await sample();
  const git = (cwd: string, ...args: string[]): Ran => run("git", ["-c", "user.name=t", "-c", "user.email=t@example.com", ...args], cwd);
  assert.equal(git(dir, "init", "-q", "-b", "main").code, 0);
  assert.equal(git(dir, "commit", "-q", "--allow-empty", "-m", "x").code, 0);
  const linked = fresh();
  assert.equal(git(dir, "worktree", "add", "-q", linked, "-b", "topic").code, 0);
  for (const args of [[], ["none"], ["status"], ["detach"], ["attach", "--to", scratch]]) same(["worktree", ...args], linked);
  for (const args of [["status"], ["detach"], ["attach"]]) same(["worktree", ...args], dir);

  assert.equal(rust(["worktree", "attach"], linked).out, `attached → ${join(dir, ".avcs")}\n`);
  const pointer = await readFile(join(linked, ".avcs"), "utf8");
  const exclude = await readFile(join(dir, ".git/info/exclude"), "utf8");
  assert.match(exclude, /^\/\.avcs$/m);
  assert.equal(same(["worktree", "attach"], linked).code, 0);
  assert.equal(await readFile(join(linked, ".avcs"), "utf8"), pointer);
  assert.equal(await readFile(join(dir, ".git/info/exclude"), "utf8"), exclude);
  assert.match(same(["worktree", "status"], linked).out, /attached/);
  assert.equal(same(["log"], linked).out, ts(["log"], dir).out);
  assert.equal(rust(["worktree", "detach"], linked).code, 0);
  await assert.rejects(stat(join(linked, ".avcs")));
  assert.equal((await stat(join(dir, ".avcs/objects"))).isDirectory(), true);

  // 다른 것이 만든 파일과 링크는 건드리지 않는다.
  const mine = join(linked, "mine");
  await writeFile(mine, "mine\n");
  await symlink(mine, join(linked, ".avcs"));
  for (const sub of ["attach", "detach"]) assert.equal(rust(["worktree", sub], linked).code, 1);
  assert.equal(await readFile(mine, "utf8"), "mine\n");
  await rm(join(linked, ".avcs"));
  await writeFile(join(linked, ".avcs"), "mine\n");
  for (const sub of ["attach", "detach"]) assert.equal(rust(["worktree", sub], linked).code, 1);
  assert.equal(await readFile(join(linked, ".avcs"), "utf8"), "mine\n");
  await rm(join(linked, ".avcs"));
  await (await Repo.open(dir)).setGitMode("committed");
  assert.equal(same(["worktree", "attach"], linked).code, 1);
});

test("undo 는 두 구현이 같은 작업을 뷰에서 뺀다", async () => {
  const { dir, ops } = await sample();
  assert.equal(rust(["checkout"], dir).code, 0);
  for (const [path, line] of [["one.txt", "main"], ["two.txt", "main"], ["three.txt", "rel/1"]] as const) {
    await writeFile(join(dir, path), "x\n");
    assert.equal(ts(["commit", "-m", path, "--line", line], dir).code, 0);
  }
  for (const args of [[], ["--last", ops[0]!], ["operation_0"]]) assert.equal(rust(["undo", ...args], dir).code, 1, args.join(" "));
  /** 기록의 oid 는 시각에 딸렸다. */
  const both = async (args: string[], from: string): Promise<{ out: string; rust: string }> => {
    const [r, t] = [await copyOf(from), await copyOf(from)];
    const [ofRust, ofTs] = [rust(["undo", ...args], r), ts(["undo", ...args], t)];
    const plain = (x: Ran): Ran => ({ ...x, out: x.out.replace(/^recorded as undo_\w+$/m, "recorded") });
    assert.deepEqual(plain(ofRust), plain(ofTs), args.join(" "));
    assert.equal(ofRust.code, 0);
    const said = async (at: string): Promise<unknown> => {
      const repo = await Repo.open(at);
      const undos = (await repo.listUndos()).map(({ oid: _o, viewOid: _v, createdAt: _c, ...rest }) => rest);
      return { undos, main: (await repo.materialize()).treeHash, line: (await repo.materialize("rel/1")).treeHash, query: (await repo.getView("main")).query };
    };
    assert.deepEqual(await said(r), await said(t));
    return { out: ofRust.out, rust: r };
  };
  const last = await both(["--last", "--reason", "까닭", "--author", "human:h"], dir);
  assert.match(last.out, /^undid 1 op\(s\) in base view/);
  const before = await both(["--last"], last.rust);
  assert.doesNotMatch(rust(["materialize"], before.rust).out, /one\.txt|two\.txt/);
  assert.match((await both(["--last", "--line", "rel/1"], dir)).out, /avcs checkout rel\/1/);
  const named = await both([ops[2]!, "--reason", ops[0]!], dir);
  assert.match((await both([ops[2]!], named.rust)).out, /already undone/);
  assert.match(rust(["log"], named.rust).out, /undone by/);

  await writeFile(join(dir, ".avcs/pushed-ops.json"), JSON.stringify({ [ops[2]!]: ["http://h"] }));
  for (const by of [rust, ts]) {
    const refused = by(["undo", ops[2]!], dir);
    assert.equal(refused.code, 1);
    assert.match(refused.err, /already been pushed/);
  }
});

test("gc 는 아무것도 가리키지 않는 내용만 지운다", async () => {
  const { dir, repo } = await sample();
  const orphan = await repo.putBlob("orphan\n");
  const files = (await readdir(join(dir, ".avcs/objects"), { recursive: true })).filter((f) => f.endsWith(`${orphan}.json`));
  assert.equal(files.length, 1);
  const early = rust(["gc"], dir);
  assert.match(early.out, /^collected 0 orphan/);
  assert.match(early.err, /1 orphan blob\(s\) are less than an hour old/);
  const old = new Date(Date.now() - 2 * 3600_000);
  await utimes(join(dir, ".avcs/objects", files[0]!), old, old);
  assert.match(same(["gc", "--dry-run"], dir).out, /^would collect 1 orphan/);
  assert.equal(await repo.store.has(orphan), true);
  const [r, t] = [await copyOf(dir), await copyOf(dir)];
  for (const at of [r, t]) await utimes(join(at, ".avcs/objects", files[0]!), old, old);
  const [ofRust, ofTs] = [rust(["gc"], r), ts(["gc"], t)];
  assert.deepEqual(ofRust, ofTs);
  assert.match(ofRust.out, /^collected 1 orphan/);
  for (const at of [r, t]) assert.match(same(["fsck"], at).out, /healthy/);
  assert.equal(await (await Repo.open(r)).store.has(orphan), false);
});

const git = (cwd: string, ...args: string[]): Ran => run("git", ["-c", "user.name=t", "-c", "user.email=t@example.com", ...args], cwd);
/** `files` 를 쓰고 git 과 avcs 에 함께 커밋한다. 그 커밋의 작업들을 돌려준다. */
const commitBoth = async (dir: string, files: Record<string, string>): Promise<string[]> => {
  const ops = async (): Promise<string[]> => (await (await Repo.open(dir)).store.collect<Operation>("operation")).map((o) => o.oid!);
  for (const [path, text] of Object.entries(files)) await writeFile(join(dir, path), text);
  assert.equal(git(dir, "add", "-A").code, 0);
  assert.equal(git(dir, "commit", "-q", "-m", Object.keys(files).join(" ")).code, 0);
  const before = await ops();
  const done = rust(["commit", "-m", "x"], dir);
  assert.equal(done.code, 0, done.err);
  return (await ops()).filter((oid) => !before.includes(oid));
};
const SECRET = "s3cret-text";
/** 커밋 둘이 두 곳에 있고 뒤의 것에 비밀이 든 저장소. */
const leaked = async (): Promise<{ dir: string; good: string[]; bad: string[] }> => {
  const dir = fresh();
  await mkdir(dir);
  assert.equal(git(dir, "init", "-q", "-b", "main").code, 0);
  assert.equal(rust(["init", "--no-hooks"], dir).code, 0);
  const good = await commitBoth(dir, { "app.ts": "one\n" });
  return { dir, good, bad: await commitBoth(dir, { "config.ts": `${SECRET}\n` }) };
};
const inGit = (dir: string): boolean => git(dir, "log", "--all", "-S", SECRET, "--format=%H").out !== "";
const evicted = async (dir: string, op: string): Promise<boolean> => {
  const { store } = await Repo.open(dir);
  const blob = await store.get(((await store.get(op)) as Operation).body.blobOid!);
  return (blob as unknown as { undoOid?: string }).undoOid !== undefined;
};

test("undo --purge 는 두 구현이 같은 내용을 지운다", async () => {
  const { dir, ops } = await sample();
  assert.equal(rust(["checkout"], dir).code, 0);
  // 뒤의 것과 셋째 파일은 내용이 같다.
  for (const [path, text] of [["two.txt", "c.txt\n"], ["one.txt", "one\n"]] as const) {
    await writeFile(join(dir, path), text);
    await writeFile(join(dir, `${path}.more`), `${path}\n`);
    assert.equal(ts(["commit", "-m", "x"], dir).code, 0);
  }
  let from = dir;
  for (const args of [["--last", "--purge", "--reason", "까닭"], ["--purge", "--last", "--no-git"]]) {
    const [r, t] = [await copyOf(from), await copyOf(from)];
    const plain = (x: Ran): Ran => ({ ...x, out: x.out.replace(/^recorded as undo_\w+$/m, "recorded") });
    const [ofRust, ofTs] = [rust(["undo", ...args], r), ts(["undo", ...args], t)];
    assert.deepEqual(plain(ofRust), plain(ofTs));
    assert.match(ofRust.out, /purged \d blob/);
    const said = async (at: string): Promise<unknown> => (await (await Repo.open(at)).listUndos()).map(({ oid: _o, viewOid: _v, createdAt: _c, ...rest }) => rest);
    assert.deepEqual(await said(r), await said(t));
    // 지워진 내용은 다시 커밋되지 않고, 저장소는 멀쩡하다.
    assert.equal(rust(["commit", "-m", "again"], r).code, 1);
    assert.match(same(["fsck"], r).out, /healthy/);
    from = r;
  }
  assert.equal(await evicted(from, ops[2]!), false);
});

test("undo --purge 는 이 브랜치 끝에만 있는 내용을 git 에서도 지운다", async () => {
  const { dir, bad } = await leaked();
  // 고쳐 쓴 커밋의 앞 판에도 남지 않는다.
  assert.equal(git(dir, "commit", "-q", "--amend", "-m", "amended").code, 0);
  const old = git(dir, "log", "-g", "--format=%H").out.trim().split("\n");
  assert.equal(old.length, 3);
  // 다른 일의 stash 는 하나도 잃지 않는다.
  const base = git(dir, "rev-parse", "HEAD~1").out.trim();
  assert.equal(git(dir, "checkout", "-q", "--detach", base).code, 0);
  for (const n of [1, 2]) {
    await writeFile(join(dir, "app.ts"), `${n}\n`);
    assert.equal(git(dir, "stash").code, 0);
  }
  assert.equal(git(dir, "checkout", "-q", "main").code, 0);
  const done = rust(["undo", "--last", "--purge"], dir);
  assert.equal(done.code, 0, done.err);
  assert.match(done.out, /git: removed 1 commit\(s\).*pruned/);
  assert.equal(git(dir, "rev-parse", "HEAD").out.trim(), base);
  for (const gone of old.slice(0, 2)) assert.notEqual(git(dir, "cat-file", "-e", gone).code, 0);
  assert.equal(git(dir, "stash", "list").out.trim().split("\n").length, 2);
  assert.equal(await evicted(dir, bad[0]!), true);
  assert.equal(await readFile(join(dir, "config.ts"), "utf8"), `${SECRET}\n`);
  assert.equal(git(dir, "status", "--porcelain").out, "?? config.ts\n");
});

test("undo --purge 는 git 에 물을 수 없으면 그렇다고 알린다", async () => {
  const { dir, bad } = await leaked();
  await writeFile(join(dir, "HEAD"), "1\n");
  await mkdir(join(dir, "refs"));
  const done = rust(["undo", "--last", "--purge"], dir);
  assert.match(done.out, /git: those bytes may be in git too, and avcs did NOT remove them/);
  assert.ok(done.out.includes(`${await realpath(dir)} has a HEAD`), done.out);
  assert.equal(await evicted(dir, bad[0]!), true);
  assert.equal(inGit(dir), true);
});

test("undo --purge 는 첫 커밋뿐인 브랜치도 비운다", async () => {
  const dir = fresh();
  await mkdir(dir);
  assert.equal(git(dir, "init", "-q", "-b", "main").code, 0);
  assert.equal(rust(["init", "--no-hooks"], dir).code, 0);
  await commitBoth(dir, { "config.ts": SECRET });
  const first = git(dir, "rev-parse", "HEAD").out.trim();
  assert.match(rust(["undo", "--last", "--purge"], dir).out, /unborn/);
  assert.notEqual(git(dir, "cat-file", "-e", first).code, 0);
  assert.equal(git(dir, "status", "--porcelain").out, "?? config.ts\n");
});

test("undo --purge 는 다른 것을 잃게 되면 git 을 그대로 둔다", async () => {
  /** 비밀이 든 커밋 위의 stash 뒤에, 그 앞 커밋 위의 stash 를 하나 더 둔다. */
  const stashed = async (dir: string): Promise<void> => {
    for (const at of ["HEAD", "HEAD~1"]) {
      assert.equal(git(dir, "checkout", "-q", "--detach", at).code, 0);
      await writeFile(join(dir, "app.ts"), "mine\n");
      assert.equal(git(dir, "stash").code, 0);
    }
    assert.equal(git(dir, "checkout", "-q", "main").code, 0);
  };
  type Case = { why: RegExp; before: (dir: string) => Promise<unknown>; fix?: (dir: string) => unknown };
  const cases: Case[] = [
    { why: /already on a remote/, before: async (dir) => git(dir, "update-ref", "refs/remotes/origin/main", "HEAD") },
    { why: /not at the tip/, before: (dir) => commitBoth(dir, { "later.ts": "later\n" }) },
    { why: /HEAD is detached/, before: async (dir) => git(dir, "checkout", "-q", "--detach"), fix: (dir) => git(dir, "checkout", "-q", "main") },
    { why: /another ref/, before: async (dir) => git(dir, "tag", "v1"), fix: (dir) => git(dir, "tag", "-d", "v1") },
    { why: /another ref/, before: stashed },
    { why: /another ref/, before: async (dir) => git(dir, "worktree", "add", "-q", "--detach", fresh(), git(dir, "commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", "s").out.trim()) },
    { why: /not clean/, before: (dir) => writeFile(join(dir, "app.ts"), "mine\n"), fix: (dir) => git(dir, "checkout", "-q", "app.ts") },
    {
      why: /carries work you did not undo/,
      before: async (dir) => {
        await writeFile(join(dir, "more.ts"), "more\n");
        git(dir, "add", "-A");
        return git(dir, "commit", "-q", "--amend", "-m", "both");
      },
    },
  ];
  for (const { why, before, fix } of cases) {
    const { dir, bad } = await leaked();
    await before(dir);
    const refs = git(dir, "for-each-ref").out;
    const done = rust(["undo", ...bad, "--purge"], dir);
    assert.equal(done.code, 0, done.err);
    assert.match(done.out, why);
    assert.match(done.out, /still on disk/);
    assert.equal(await evicted(dir, bad[0]!), true);
    assert.equal(git(dir, "for-each-ref").out, refs);
    assert.equal(inGit(dir), true);
    if (!fix) continue;
    fix(dir);
    const again = rust(["undo", "--purge", ...bad], dir);
    assert.match(again.out, /nothing to undo[^]*git: removed 1 commit/);
    assert.equal(inGit(dir), false);
  }
});

test("undo --purge 는 git 에 있는 다른 판을 지우지 않는다", async () => {
  // 비밀은 avcs 에만 있고, git 에는 앞의 판만 있다.
  const { dir, good } = await leaked();
  await writeFile(join(dir, "app.ts"), `${SECRET}-2\n`);
  assert.equal(rust(["commit", "-m", "x"], dir).code, 0);
  const head = git(dir, "rev-parse", "HEAD").out;
  const done = rust(["undo", "--last", "--purge"], dir);
  assert.doesNotMatch(done.out, /git:/);
  assert.equal(git(dir, "rev-parse", "HEAD").out, head);
  assert.equal(await evicted(dir, good[0]!), false);

  // 같은 파일의 앞 판은 남고, 비밀이 든 커밋만 간다.
  await commitBoth(dir, { "app.ts": `${SECRET}-3\n` });
  const kept = await copyOf(dir);
  assert.match(rust(["undo", "--last", "--purge", "--no-git"], kept).out, /git: --no-git/);
  assert.equal(git(kept, "log", "--format=%H").out, git(dir, "log", "--format=%H").out);
  assert.match(rust(["undo", "--last", "--purge"], dir).out, /removed 1 commit/);
  assert.equal(git(dir, "rev-parse", "HEAD").out, head);
});

/** git 과 avcs 가 `dir` 에서 시작하는 저장소. `mode` 는 `avcs init` 에 더 줄 것. */
const bothIn = async (dir: string, ...mode: string[]): Promise<void> => {
  await mkdir(dir, { recursive: true });
  assert.equal(git(dir, "init", "-q", "-b", "main").code, 0);
  assert.equal(rust(["init", "--no-hooks", ...mode], dir).code, 0);
};

test("undo --purge 는 git 의 하위 폴더와 어떤 이름의 파일에서도 같은 것을 지운다", { skip: process.platform === "win32" }, async () => {
  const top = fresh();
  const dir = join(top, "sub");
  await mkdir(dir, { recursive: true });
  assert.equal(git(top, "init", "-q", "-b", "main").code, 0);
  assert.equal(rust(["init", "--no-hooks"], dir).code, 0);
  await commitBoth(dir, { "app.ts": "one\n" });
  const base = git(dir, "rev-parse", "HEAD").out;
  await commitBoth(dir, { ":설정.ts": `${SECRET}\n` });
  const done = rust(["undo", "--last", "--purge"], dir);
  assert.match(done.out, /git: removed 1 commit/);
  assert.equal(done.out.match(/still on disk/g)?.length, 1);
  assert.equal(git(dir, "rev-parse", "HEAD").out, base);
  assert.equal(inGit(dir), false);
  assert.notEqual(git(dir, "rev-parse", "-q", "--verify", "ORIG_HEAD").code, 0);
});

test("undo --purge 는 git 이 바꿔 저장하는 파일도 찾는다", async () => {
  const { dir } = await leaked();
  await commitBoth(dir, { ".gitattributes": "*.txt text\n" });
  const base = git(dir, "rev-parse", "HEAD").out;
  await commitBoth(dir, { "crlf.txt": "other\r\n" });
  assert.equal(git(dir, "show", "HEAD:crlf.txt").out, "other\n");
  assert.match(rust(["undo", "--last", "--purge"], dir).out, /git: removed 1 commit/);
  assert.equal(git(dir, "rev-parse", "HEAD").out, base);
});

test("undo --purge 는 경로를 따로 적지 않은 작업의 파일도 찾는다", async () => {
  const { dir } = await leaked();
  const base = git(dir, "rev-parse", "HEAD").out;
  await writeFile(join(dir, "app.ts"), "other\n");
  assert.equal(git(dir, "commit", "-q", "-a", "-m", "app").code, 0);
  const repo = await Repo.open(dir);
  const intentOid = await repo.createIntent({ title: "x", owner: "human:h" });
  const sessionOid = await repo.startSession({ intentOid, actor });
  const op = await repo.proposeOperation({
    sessionOid, intentOid, actor, target: { entityKind: "file", entityId: "app.ts" }, declaredPurpose: "x",
    causalDeps: await repo.store.listOids("operation"), body: { kind: "put_file", blobOid: await repo.putBlob("other\n") },
  });
  assert.match(rust(["undo", "--purge", op], dir).out, /git: removed 1 commit/);
  assert.equal(git(dir, "rev-parse", "HEAD").out, base);
});

test("undo --purge 는 이름이 바뀐 파일의 앞 이름도 되돌린 것으로 센다", async () => {
  const dir = fresh();
  await bothIn(dir);
  const text = Array.from({ length: 20 }, (_, i) => `line ${i}\n`).join("");
  await commitBoth(dir, { "old.ts": text });
  const base = git(dir, "rev-parse", "HEAD").out;
  await rm(join(dir, "old.ts"));
  await commitBoth(dir, { "new.ts": `${text}${SECRET}\n` });
  assert.match(rust(["undo", "--last", "--purge"], dir).out, /git: removed 1 commit/);
  assert.equal(git(dir, "rev-parse", "HEAD").out, base);
});

test("undo --purge 는 git 에 담긴 저장소의 사본도 지운다", async () => {
  const dir = fresh();
  await bothIn(dir, "--mode", "committed");
  await commitBoth(dir, { "app.ts": "one\n" });
  git(dir, "add", "-A");
  assert.equal(git(dir, "commit", "-q", "-m", "store").code, 0);
  const base = git(dir, "rev-parse", "HEAD").out;
  // 파일은 git 에 없고, 저장소의 내용만 있다.
  await writeFile(join(dir, "config.ts"), `${SECRET}\n`);
  assert.equal(rust(["commit", "-m", "x"], dir).code, 0);
  git(dir, "add", ".avcs");
  assert.equal(git(dir, "commit", "-q", "-m", "store").code, 0);
  assert.match(rust(["undo", "--last", "--purge"], dir).out, /git: removed 1 commit/);
  assert.equal(git(dir, "rev-parse", "HEAD").out, base);
});

test("undo --purge 는 한 줄로 이어지지 않은 커밋을 git 에서 빼지 않는다", async () => {
  const refused = async (dir: string, ops: string[], why: RegExp): Promise<void> => {
    const [refs, head] = [git(dir, "for-each-ref").out, git(dir, "rev-parse", "HEAD").out];
    const done = rust(["undo", "--purge", ...ops], dir);
    assert.equal(done.code, 0, done.err);
    assert.match(done.out, why);
    assert.deepEqual([git(dir, "for-each-ref").out, git(dir, "rev-parse", "HEAD").out], [refs, head]);
  };
  // 다른 브랜치에만 있다.
  const other = await leaked();
  git(other.dir, "branch", "keep");
  git(other.dir, "reset", "-q", "--hard", "HEAD~1");
  await refused(other.dir, other.bad, /is not on the first-parent line of main/);

  // 버리면서 합친 브랜치에 있다.
  const dropped = await leaked();
  git(dropped.dir, "checkout", "-q", "-b", "side");
  git(dropped.dir, "checkout", "-q", "main");
  git(dropped.dir, "reset", "-q", "--hard", "HEAD~1");
  assert.equal(git(dropped.dir, "merge", "-q", "--no-ff", "-s", "ours", "-m", "merge", "side").code, 0);
  git(dropped.dir, "branch", "-D", "side");
  await refused(dropped.dir, dropped.bad, /is not on the first-parent line of main/);

  // 합치는 커밋에 들었다.
  const merged = fresh();
  await bothIn(merged);
  await commitBoth(merged, { "app.ts": "one\n" });
  git(merged, "checkout", "-q", "-b", "side");
  assert.equal(git(merged, "commit", "-q", "--allow-empty", "-m", "side").code, 0);
  git(merged, "checkout", "-q", "main");
  git(merged, "merge", "-q", "--no-ff", "--no-commit", "side");
  await refused(merged, await commitBoth(merged, { "config.ts": `${SECRET}\n` }), /a merge commit is in the run/);
});

test("undo --purge 는 사이에 다른 커밋이 있으면 git 을 그대로 둔다", async () => {
  // 되돌린 파일의 커밋이지만, 그 내용은 다른 작업에도 있어 남는다.
  const kept = await leaked();
  const more = [...await commitBoth(kept.dir, { "config.ts": "one\n" }), ...await commitBoth(kept.dir, { "config.ts": `${SECRET}-2\n` })];
  const head = git(kept.dir, "rev-parse", "HEAD").out;
  const done = rust(["undo", "--purge", ...kept.bad, ...more], kept.dir);
  assert.match(done.out, /it does not hold the evicted bytes: config\.ts/);
  assert.match(done.out, /kept 1 blob/);
  assert.equal(git(kept.dir, "rev-parse", "HEAD").out, head);

  // 아무것도 바꾸지 않은 커밋이다.
  const empty = await leaked();
  assert.equal(git(empty.dir, "commit", "-q", "--allow-empty", "-m", "a note").code, 0);
  const last = await commitBoth(empty.dir, { "config.ts": `${SECRET}-2\n` });
  assert.match(rust(["undo", "--purge", ...empty.bad, ...last], empty.dir).out, /it does not hold the evicted bytes: a note/);
  assert.equal(inGit(empty.dir), true);
});

test("undo --purge 는 지운 뒤에 다시 불러도 그 내용이 든 커밋만 지운다", async () => {
  const { dir } = await leaked();
  const bad = await commitBoth(dir, { "app.ts": `${SECRET}-2\n` });
  const base = git(dir, "rev-parse", "HEAD~1").out;
  assert.match(rust(["undo", "--purge", "--no-git", ...bad], dir).out, /git: --no-git/);
  const second = rust(["undo", "--purge", ...bad], dir).out;
  assert.match(second, /git: removed 1 commit/);
  assert.doesNotMatch(second, /could not be told/);
  assert.equal(git(dir, "rev-parse", "HEAD").out, base);
  // 이제 이름으로 물을 수 없으니, 없다고 하지 않는다.
  const again = rust(["undo", "--purge", ...bad], dir);
  assert.equal(again.code, 0, again.err);
  assert.match(again.out, /only asked about app\.ts — whether it has them elsewhere could not be told/);

  // 먼저 지운 것과 함께 부른다.
  const two = await leaked();
  const last = await commitBoth(two.dir, { "config.ts": `${SECRET}-2\n` });
  assert.match(rust(["undo", "--purge", "--no-git", ...last], two.dir).out, /git: --no-git/);
  assert.match(rust(["undo", "--purge", ...two.bad, ...last], two.dir).out, /git: removed 2 commit/);
  assert.equal(inGit(two.dir), false);

  // git 이 줄 끝을 바꿔 저장한 것도 알아본다.
  const crlf = await leaked();
  await commitBoth(crlf.dir, { ".gitattributes": "*.txt text\n" });
  const lines = await commitBoth(crlf.dir, { "crlf.txt": "other\r\n" });
  assert.match(rust(["undo", "--purge", "--no-git", ...lines], crlf.dir).out, /git: --no-git/);
  assert.match(rust(["undo", "--purge", ...lines], crlf.dir).out, /git: removed 1 commit/);
});

/** git 에만 손으로 커밋한다. */
const commitGit = async (dir: string, files: Record<string, string>): Promise<string> => {
  for (const [path, text] of Object.entries(files)) await writeFile(join(dir, path), text);
  assert.equal(git(dir, "add", "-A").code, 0);
  assert.equal(git(dir, "commit", "-q", "-m", "by hand").code, 0);
  return git(dir, "rev-parse", "HEAD").out;
};
const NOT_IN_AVCS = /git: \d version\(s\) of [^]* in git are not in avcs/;
const STILL = /git: git still has those bytes, and avcs did NOT remove them/;

test("undo --purge 는 git 에만 있는 판의 커밋을 남기고, 그런 판이 있다고 알린다", async () => {
  // 내용이 같은 파일 둘을 함께 되돌린다.
  const { dir } = await leaked();
  const base = await commitGit(dir, { "one.env": "by hand 1\n", "two.env": "by hand 2\n" });
  const both = await commitBoth(dir, { "one.env": `${SECRET}-2\n`, "two.env": `${SECRET}-2\n` });
  const later = await copyOf(dir);
  const done = rust(["undo", "--purge", ...both], dir);
  assert.equal(done.code, 0, done.err);
  assert.match(done.out, /git: removed 1 commit\(s\)[^\n]*pruned/);
  assert.match(done.out, /git: 2 version\(s\) of one\.env, two\.env in git are not in avcs/);
  assert.equal(git(dir, "rev-parse", "HEAD").out, base);

  // avcs 의 내용을 먼저 지우고 나중에 git 을 고친다.
  assert.match(rust(["undo", "--purge", "--no-git", ...both], later).out, /git: --no-git/);
  assert.match(rust(["undo", "--purge", ...both], later).out, /git: removed 1 commit/);
  assert.equal(git(later, "rev-parse", "HEAD").out, base);

  // 지울 커밋에 git 에만 있는 판이 함께 들었다.
  const mixed = await leaked();
  const ops = await commitBoth(mixed.dir, { "one.env": `${SECRET}-2\n`, "two.env": `${SECRET}-3\n` });
  await writeFile(join(mixed.dir, "two.env"), "by hand\n");
  assert.equal(git(mixed.dir, "commit", "-q", "-a", "--amend", "-m", "mixed").code, 0);
  const head = git(mixed.dir, "rev-parse", "HEAD").out;
  assert.match(rust(["undo", "--purge", ...ops], mixed.dir).out, /it has a version of two\.env that avcs does not have/);
  assert.equal(git(mixed.dir, "rev-parse", "HEAD").out, head);
});

test("undo --purge 는 git 에만 있는 빈 판의 커밋을 남기고, 다른 판이라고 알리지 않는다", async () => {
  // 앞의 커밋에 있다.
  const { dir } = await leaked();
  const base = await commitGit(dir, { "new.env": "" });
  const ops = await commitBoth(dir, { "new.env": `${SECRET}-2\n` });
  const done = rust(["undo", "--purge", ...ops], dir);
  assert.equal(done.code, 0, done.err);
  assert.match(done.out, /git: removed 1 commit\(s\)[^\n]*pruned/);
  assert.doesNotMatch(done.out, /WARNING|not in avcs|could not be told/);
  assert.equal(git(dir, "rev-parse", "HEAD").out, base);

  // 되돌린 내용과 같은 커밋에 있다.
  const mixed = await leaked();
  const both = await commitBoth(mixed.dir, { "one.env": `${SECRET}-2\n`, "two.env": `${SECRET}-3\n` });
  await writeFile(join(mixed.dir, "two.env"), "");
  assert.equal(git(mixed.dir, "commit", "-q", "-a", "--amend", "-m", "mixed").code, 0);
  const head = git(mixed.dir, "rev-parse", "HEAD").out;
  assert.match(rust(["undo", "--purge", ...both], mixed.dir).out, /it has a version of two\.env that avcs does not have/);
  assert.equal(git(mixed.dir, "rev-parse", "HEAD").out, head);

  // 비지 않은 판만 센다.
  const two = await leaked();
  await commitGit(two.dir, { "new.env": "" });
  await commitGit(two.dir, { "new.env": "by hand\n" });
  const last = await commitBoth(two.dir, { "new.env": `${SECRET}-2\n` });
  assert.match(rust(["undo", "--purge", ...last], two.dir).out, /git: 1 version\(s\) of new\.env in git are not in avcs/);

  // 브랜치에 그것만 있고 되돌린 내용은 git 에 없다.
  const only = await leaked();
  await writeFile(join(only.dir, "config.ts"), "");
  git(only.dir, "commit", "-q", "-a", "--amend", "-m", "empty");
  git(only.dir, "reflog", "expire", "--expire=now", "--all");
  git(only.dir, "gc", "-q", "--prune=now");
  const kept = git(only.dir, "rev-parse", "HEAD").out;
  const none = rust(["undo", "--purge", ...only.bad], only.dir);
  assert.equal(none.code, 0, none.err);
  assert.doesNotMatch(none.out, /git:/);
  assert.equal(git(only.dir, "rev-parse", "HEAD").out, kept);
});

test("undo --purge 는 git 의 커밋에 다른 판이 있으면 알린다", async () => {
  const { dir, bad } = await leaked();
  await writeFile(join(dir, "config.ts"), `${SECRET}\nmore\n`);
  assert.equal(git(dir, "commit", "-q", "-a", "--amend", "-m", "more").code, 0);
  const head = git(dir, "rev-parse", "HEAD").out;
  const done = rust(["undo", "--purge", ...bad], dir);
  assert.equal(done.code, 0, done.err);
  assert.match(done.out, NOT_IN_AVCS);
  assert.match(done.out, STILL);
  assert.equal(git(dir, "rev-parse", "HEAD").out, head);
  // 빈 파일이 avcs 에 있고 줄 끝이 달라도 다른 판이다.
  const crlf = await leaked();
  await commitBoth(crlf.dir, { "empty.txt": "" });
  await commitGit(crlf.dir, { "win.txt": "by hand\r\n" });
  const win = await commitBoth(crlf.dir, { "win.txt": `${SECRET}-2\n` });
  assert.match(rust(["undo", "--purge", ...win], crlf.dir).out, /removed 1 commit[^]*git: 1 version\(s\) of win\.txt/);
  // reflog 에 앞의 판이 없어도 그렇다.
  const clean = await leaked();
  await writeFile(join(clean.dir, "config.ts"), `${SECRET}\nmore\n`);
  git(clean.dir, "commit", "-q", "-a", "--amend", "-m", "more");
  git(clean.dir, "reflog", "expire", "--expire=now", "--all");
  git(clean.dir, "gc", "-q", "--prune=now");
  const said = rust(["undo", "--purge", ...clean.bad], clean.dir).out;
  assert.match(said, /git: 1 version\(s\) of config\.ts in git are not in avcs/);
  assert.doesNotMatch(said, STILL);
});

test("undo --purge 는 모든 stash 를 보고 하나라도 그 내용이 있으면 git 을 그대로 둔다", async () => {
  const { dir } = await leaked();
  const bad = async (): Promise<string[]> => commitBoth(dir, { "app.ts": `${SECRET}-2\n` });
  // 앞의 커밋 위에서 넣어 둔 것이라, 지울 커밋으로 이어지지 않는다.
  for (const text of [`${SECRET}-2\n`, "mine\n"]) {
    await writeFile(join(dir, "app.ts"), text);
    assert.equal(git(dir, "stash").code, 0);
  }
  const ops = await bad();
  const head = git(dir, "rev-parse", "HEAD").out;
  const done = rust(["undo", "--purge", ...ops], dir);
  assert.equal(done.code, 0, done.err);
  assert.match(done.out, /avcs did NOT remove them/);
  assert.match(done.out, /is not on the first-parent line of main/);
  assert.equal(git(dir, "rev-parse", "HEAD").out, head);
  assert.equal(git(dir, "stash", "drop", "-q", "stash@{1}").code, 0);
  assert.match(rust(["undo", "--purge", ...ops], dir).out, /git: removed 1 commit/);
  assert.equal(git(dir, "stash", "list").out.trim().split("\n").length, 1);
});

test("undo --purge 는 브랜치에 없어도 git 에 남은 내용을 알린다", async () => {
  const cases: [string, (dir: string) => Promise<unknown>][] = [
    ["reflog", async (dir) => git(dir, "reset", "-q", "--hard", "HEAD~1")],
    ["index", async (dir) => {
      git(dir, "reset", "-q", "--soft", "HEAD~1");
      git(dir, "reflog", "expire", "--expire=now", "--all");
      git(dir, "update-ref", "-d", "ORIG_HEAD");
      return git(dir, "gc", "-q", "--prune=now");
    }],
    ["다른 이름", async (dir) => {
      git(dir, "mv", "config.ts", "moved.ts");
      git(dir, "commit", "-q", "--amend", "-m", "moved");
      git(dir, "reflog", "expire", "--expire=now", "--all");
      return git(dir, "gc", "-q", "--prune=now");
    }],
  ];
  for (const [what, before] of cases) {
    const { dir, bad } = await leaked();
    await before(dir);
    const kept = await copyOf(dir);
    const done = rust(["undo", "--purge", ...bad], dir);
    assert.equal(done.code, 0, `${what}: ${done.err}`);
    assert.match(done.out, STILL, what);
    const check = /as this must fail: {2}git cat-file -e (\w+)/.exec(done.out)![1]!;
    assert.equal(git(dir, "cat-file", "-p", check).out, `${SECRET}\n`, what);
    assert.match(rust(["undo", "--purge", "--no-git", ...bad], kept).out, /git: --no-git/, what);
    // 내용이 없어진 뒤에 다시 불러도, 그 파일의 것이면 찾는다.
    if (what !== "다른 이름") assert.match(rust(["undo", "--purge", ...bad], kept).out, STILL, what);
    else assert.match(rust(["undo", "--purge", ...bad], kept).out, /whether it has them elsewhere could not be told/);
  }
  // 알려 준 대로 하면 없어진다.
  const { dir, bad } = await leaked();
  git(dir, "reset", "-q", "--hard", "HEAD~1");
  const check = /git cat-file -e (\w+)/.exec(rust(["undo", "--purge", ...bad], dir).out)![1]!;
  assert.equal(git(dir, "reflog", "expire", "--expire-unreachable=now", "HEAD", "main").code, 0);
  assert.equal(git(dir, "update-ref", "-d", "ORIG_HEAD").code, 0);
  assert.equal(git(dir, "gc", "-q", "--prune=now").code, 0);
  assert.notEqual(git(dir, "cat-file", "-e", check).code, 0);
});

test("undo --purge 는 커밋을 지운 뒤에도 같은 내용이 git 에 있으면 실패로 끝난다", async () => {
  const { dir } = await leaked();
  await commitGit(dir, { "copy.txt": `${SECRET}-2\n` });
  await rm(join(dir, "copy.txt"));
  const base = await commitGit(dir, {});
  const bad = await commitBoth(dir, { "new.ts": `${SECRET}-2\n` });
  const done = rust(["undo", "--purge", ...bad], dir);
  assert.equal(done.code, 1, done.out);
  assert.match(done.out, /git: removed 1 commit\(s\) holding those bytes from `main`\.\n/);
  assert.match(done.out, /WARNING: git can still read \w+/);
  assert.equal(git(dir, "rev-parse", "HEAD").out, base);
});

test("undo --purge 는 첫 커밋까지 지워 브랜치가 비어도 남은 것이 없음을 확인한다", async () => {
  const dir = fresh();
  await mkdir(dir);
  assert.equal(git(dir, "init", "-q", "-b", "main").code, 0);
  assert.equal(rust(["init", "--no-hooks"], dir).code, 0);
  const only = await commitBoth(dir, { "app.ts": `${SECRET}\n` });
  const ran = rust(["undo", "--purge", ...only], dir);
  assert.equal(ran.code, 0, ran.out + ran.err);
  assert.match(ran.out, /git: removed 1 commit\(s\)[^\n]*, and pruned the objects/);
  assert.match(ran.out, /main is unborn now/);
  assert.doesNotMatch(ran.out, /WARNING|could not be told/);
});

test("undo --purge 는 전에 지운 다른 판은 알 수 없는 것으로, 그 자리의 다른 저장소는 없는 것으로 본다", async () => {
  const { dir } = await leaked();
  const first = await commitBoth(dir, { "app.ts": "first\n" });
  assert.match(rust(["undo", "--purge", "--no-git", ...first], dir).out, /git: --no-git/);
  const second = await commitBoth(dir, { "app.ts": `${SECRET}-2\n` });
  const done = rust(["undo", "--purge", ...second], dir).out;
  assert.match(done, /git: removed 1 commit/);
  assert.match(done, /git: 1 version\(s\) of app\.ts in git are not in avcs/);

  // 커밋된 것과 스테이징한 것.
  const sub = await leaked();
  const at = git(sub.dir, "rev-parse", "HEAD").out.trim();
  const link = (): number | null => git(sub.dir, "update-index", "--add", "--cacheinfo", `160000,${at},mod`).code;
  assert.equal(link(), 0);
  assert.equal(git(sub.dir, "commit", "-q", "-m", "link").code, 0);
  assert.equal(git(sub.dir, "rm", "-q", "--cached", "mod").code, 0);
  assert.equal(git(sub.dir, "commit", "-q", "-m", "no link").code, 0);
  await writeFile(join(sub.dir, "mod"), "never in git\n");
  assert.equal(rust(["commit", "-m", "x"], sub.dir).code, 0);
  assert.equal(link(), 0);
  assert.doesNotMatch(rust(["undo", "--last", "--purge"], sub.dir).out, /git:/);
});

test("undo --purge 는 병합 커밋, 폴더의 이름, git 에 없는 객체가 어떻든 같은 것을 찾는다", async () => {
  // 병합 커밋에만 있고, git 은 병합의 차이를 보이지 않게 설정되어 있다.
  const merged = await leaked();
  assert.equal(git(merged.dir, "checkout", "-q", "-b", "side").code, 0);
  await commitGit(merged.dir, { "side.txt": "side\n" });
  assert.equal(git(merged.dir, "checkout", "-q", "main").code, 0);
  assert.equal(git(merged.dir, "merge", "-q", "--no-ff", "--no-commit", "side").code, 0);
  assert.equal(rust(["commit", "-m", "side"], merged.dir).code, 0);
  const inMerge = await commitBoth(merged.dir, { "new.env": `${SECRET}-2\n` });
  assert.equal(git(merged.dir, "rev-parse", "--verify", "HEAD^2").code, 0);
  assert.equal(git(merged.dir, "config", "log.diffMerges", "off").code, 0);
  assert.match(rust(["undo", "--purge", ...inMerge], merged.dir).out, /a merge commit is in the run/);

  // 저장소의 사본이 든 폴더의 이름이 무늬처럼 생겼다.
  const top = fresh();
  const odd = join(top, "[a]");
  await mkdir(odd, { recursive: true });
  assert.equal(git(top, "init", "-q", "-b", "main").code, 0);
  assert.equal(rust(["init", "--no-hooks", "--mode", "committed"], odd).code, 0);
  await commitBoth(odd, { "app.ts": "one\n" });
  const base = await commitGit(odd, {});
  await writeFile(join(odd, "config.ts"), `${SECRET}\n`);
  assert.equal(rust(["commit", "-m", "x"], odd).code, 0);
  assert.equal(git(odd, "add", ".avcs").code, 0);
  assert.equal(git(odd, "commit", "-q", "-m", "store").code, 0);
  assert.match(rust(["undo", "--last", "--purge"], odd).out, /git: removed 1 commit/);
  assert.equal(git(odd, "rev-parse", "HEAD").out, base);

  // 커밋이 말하는 판이 git 에 없으면 무엇인지 알 수 없다.
  const { dir, bad } = await leaked();
  await writeFile(join(dir, "config.ts"), `${SECRET}\nmore\n`);
  assert.equal(git(dir, "commit", "-q", "-a", "--amend", "-m", "more").code, 0);
  const name = git(dir, "rev-parse", "HEAD:config.ts").out.trim();
  await rm(join(dir, ".git/objects", name.slice(0, 2), name.slice(2)));
  assert.match(rust(["undo", "--purge", ...bad], dir).out, /git: 1 version\(s\) of config\.ts in git are not in avcs/);

  // 내용이 남은 파일의 다른 판은 말하지 않는다.
  const kept = await leaked();
  await commitGit(kept.dir, { "same.ts": "by hand\n" });
  const two = await commitBoth(kept.dir, { "same.ts": "one\n", "new.env": `${SECRET}-2\n` });
  const said = rust(["undo", "--purge", ...two], kept.dir).out;
  assert.match(said, /git: removed 1 commit/);
  assert.doesNotMatch(said, /are not in avcs/);
});

test("undo --purge 는 커밋이 없는 브랜치와 작업 폴더가 없는 git 에서도 남은 커밋을 알린다", async () => {
  const { dir, bad } = await leaked();
  const bare = await copyOf(dir);
  const old = await copyOf(dir);
  assert.equal(git(dir, "checkout", "-q", "--orphan", "new").code, 0);
  git(dir, "rm", "-rfq", "--cached", ".");
  const unborn = rust(["undo", "--purge", ...bad], dir);
  assert.equal(unborn.code, 0, unborn.err);
  assert.match(unborn.out, /avcs did NOT remove them — the branch here has no commit yet/);
  assert.equal(git(dir, "checkout", "-q", "-f", "main").code, 0);
  assert.match(rust(["undo", "--purge", ...bad], dir).out, /git: removed 1 commit/);

  assert.equal(git(bare, "config", "core.bare", "true").code, 0);
  for (const again of [1, 2]) {
    const done = rust(["undo", "--purge", ...bad], bare);
    assert.equal(done.code, 0, done.err);
    assert.match(done.out, /avcs did NOT remove them — this repository of git has no working tree/, String(again));
  }
  // 그 안의 폴더에서도 어느 파일인지 안다.
  const inner = join(old, "sub");
  await mkdir(inner);
  await rm(join(old, ".avcs"), { recursive: true });
  assert.equal(rust(["init", "--no-hooks"], inner).code, 0);
  const deep = await commitBoth(inner, { "deep.ts": `${SECRET}-2\n` });
  assert.equal(git(old, "config", "core.bare", "true").code, 0);
  assert.match(rust(["undo", "--purge", "--no-git", ...deep], inner).out, /git: --no-git/);
  assert.match(rust(["undo", "--purge", ...deep], inner).out, /has no working tree/);
});

test("undo --purge 는 저장소가 다른 git 에 있으면 그곳에 남은 것도 알린다", async () => {
  const { dir, bad } = await leaked();
  const [work, plain] = [fresh(), fresh()];
  for (const at of [work, plain]) await mkdir(at);
  assert.equal(git(work, "init", "-q", "-b", "main").code, 0);
  for (const at of [work, plain]) {
    assert.equal(rust(["worktree", "attach", "--to", dir], at).code, 0);
    const done = rust(["undo", "--purge", ...bad], at);
    assert.equal(done.code, 0, done.err);
    assert.ok(done.out.includes(`git: the store is in ${dir}, and git still has those bytes there.`), done.out);
  }
  assert.match(rust(["undo", "--purge", ...bad], dir).out, /git: removed 1 commit/);

  // 다른 판만 있거나, 물을 수 없다.
  const other = await leaked();
  await writeFile(join(other.dir, "config.ts"), `${SECRET}\nmore\n`);
  git(other.dir, "commit", "-q", "-a", "--amend", "-m", "more");
  git(other.dir, "reflog", "expire", "--expire=now", "--all");
  git(other.dir, "gc", "-q", "--prune=now");
  await rm(join(work, ".avcs"));
  assert.equal(rust(["worktree", "attach", "--to", other.dir], work).code, 0);
  assert.match(rust(["undo", "--purge", ...other.bad], work).out, /which has a git of its own:\ngit: 1 version/);
  await rm(join(plain, ".avcs"));
  assert.equal(rust(["worktree", "attach", "--to", other.dir], plain).code, 0);
  await writeFile(join(other.dir, "HEAD"), "1\n");
  await mkdir(join(other.dir, "refs"));
  assert.match(rust(["undo", "--purge", ...other.bad], work).out, /whether git has those bytes there could not be told: .* has a HEAD/);
  assert.match(rust(["undo", "--purge", ...other.bad], plain).out, /whether git has those bytes there could not be told: .* has a HEAD/);

  // 그곳의 옛 커밋에 저장소의 사본으로만 있다.
  const { dir: copied } = await leaked();
  await writeFile(join(copied, "new.env"), `${SECRET}-2\n`);
  assert.equal(rust(["commit", "-m", "x"], copied).code, 0);
  git(copied, "add", "-f", ".avcs/objects");
  assert.equal(git(copied, "commit", "-q", "-m", "store").code, 0);
  assert.equal(git(copied, "rm", "-rq", "--cached", ".avcs").code, 0);
  assert.equal(git(copied, "commit", "-q", "-m", "no store").code, 0);
  await rm(join(plain, ".avcs"));
  assert.equal(rust(["worktree", "attach", "--to", copied], plain).code, 0);
  assert.match(rust(["undo", "--last", "--purge"], plain).out, /and git still has those bytes there\. avcs did NOT remove them/);

  // 그곳에 없으면 말하지 않는다. 같은 git 의 작업 폴더도 그렇다.
  const none = await leaked();
  await writeFile(join(none.dir, "new.ts"), "never in git\n");
  assert.equal(rust(["commit", "-m", "x"], none.dir).code, 0);
  await rm(join(work, ".avcs"));
  assert.equal(rust(["worktree", "attach", "--to", none.dir], work).code, 0);
  assert.doesNotMatch(rust(["undo", "--last", "--purge"], work).out, /git:/);
  await writeFile(join(none.dir, "new.ts"), "never in git either\n");
  assert.equal(rust(["commit", "-m", "x"], none.dir).code, 0);
  await rm(join(plain, ".avcs"));
  assert.equal(rust(["worktree", "attach", "--to", none.dir], plain).code, 0);
  assert.doesNotMatch(rust(["undo", "--last", "--purge"], plain).out, /git:/);
  const linked = fresh();
  assert.equal(git(none.dir, "worktree", "add", "-q", linked, "-b", "topic").code, 0);
  assert.equal(rust(["worktree", "attach"], linked).code, 0);
  assert.doesNotMatch(rust(["undo", "--purge", ...none.bad], linked).out, /the store is in/);
});

test("undo --purge 는 git 에 남은 것이 없으면 경고하지 않는다", async () => {
  // 앞의 판은 모두 avcs 에도 있다.
  const { dir } = await leaked();
  await commitBoth(dir, { "app.ts": "two\n" });
  await commitBoth(dir, { "app.ts": `${SECRET}-2\n` });
  const done = rust(["undo", "--last", "--purge"], dir);
  assert.equal(done.code, 0, done.err);
  assert.equal(done.out.match(/^git: /gm)?.length, 1, done.out);
  assert.match(done.out, /git: removed 1 commit\(s\)[^\n]*pruned/);
  assert.doesNotMatch(done.out, /WARNING|could not be told/);
  // git 에 넣은 적이 없다. 빈 내용은 어디에나 있다.
  await commitGit(dir, { "empty.txt": "" });
  await rm(join(dir, "empty.txt"));
  await commitGit(dir, { "app.ts": "one\n" });
  for (const text of ["only in avcs\n", ""]) {
    await writeFile(join(dir, "fresh.ts"), text);
    assert.equal(rust(["commit", "-m", "x"], dir).code, 0);
    assert.doesNotMatch(rust(["undo", "--last", "--purge"], dir).out, /git:/);
  }
  // 커밋이 아직 없는 브랜치에서도 그렇다.
  assert.equal(git(dir, "checkout", "-q", "--orphan", "new").code, 0);
  await writeFile(join(dir, "fresh.ts"), "still only in avcs\n");
  assert.equal(rust(["commit", "-m", "x"], dir).code, 0);
  const unborn = rust(["undo", "--last", "--purge"], dir);
  assert.equal(unborn.code, 0, unborn.err);
  assert.doesNotMatch(unborn.out, /git:/);
});

test("undo --purge 는 git 에 담긴 저장소의 사본이 커밋되지 않고 남아도 알린다", async () => {
  const dir = fresh();
  await bothIn(dir, "--mode", "committed");
  await commitBoth(dir, { "app.ts": "one\n" });
  await commitGit(dir, {});
  await writeFile(join(dir, "config.ts"), `${SECRET}\n`);
  assert.equal(rust(["commit", "-m", "x"], dir).code, 0);
  git(dir, "add", ".avcs");
  const kept = await copyOf(dir);
  // 버린 커밋에만 있어도 그렇다.
  const dropped = await copyOf(dir);
  assert.equal(git(dropped, "commit", "-q", "-m", "store").code, 0);
  assert.equal(git(dropped, "reset", "-q", "HEAD~1").code, 0);
  assert.match(rust(["undo", "--last", "--purge"], dropped).out, STILL);
  assert.match(rust(["undo", "--last", "--purge"], dir).out, STILL);
  // 그 자리를 채운 것은 내용이 아니다.
  const last = (await (await Repo.open(kept)).store.collect<Operation>("operation")).find((o) => o.body.path === "config.ts")!.oid!;
  assert.match(rust(["undo", "--purge", "--no-git", last], kept).out, /git: --no-git/);
  git(kept, "add", ".avcs");
  assert.doesNotMatch(rust(["undo", "--purge", last], kept).out, STILL);
});

test("undo --purge 는 git 이 내용을 놓지 않으면 실패로 끝난다", async () => {
  // 브랜치를 옮길 수 없다.
  const { dir, bad } = await leaked();
  const head = git(dir, "rev-parse", "HEAD").out;
  await writeFile(join(dir, ".git/index.lock"), "");
  const stuck = rust(["undo", "--purge", ...bad], dir);
  assert.deepEqual([stuck.code, /could NOT move `main`/.test(stuck.out)], [1, true], stuck.out);
  assert.equal(git(dir, "rev-parse", "HEAD").out, head);
  await rm(join(dir, ".git/index.lock"));

  // 다른 작업 폴더의 기록이 아직 가리킨다.
  const linked = fresh();
  assert.equal(git(dir, "worktree", "add", "-q", linked, "-b", "topic", "HEAD").code, 0);
  assert.equal(git(linked, "reset", "-q", "--hard", "HEAD~1").code, 0);
  assert.equal(git(linked, "update-ref", "-d", "ORIG_HEAD").code, 0);
  const left = rust(["undo", "--purge", ...bad], dir);
  assert.equal(left.code, 1, left.out);
  assert.match(left.out, /WARNING: git can still read \w+/);
});

test("undo --purge 는 첫 커밋을 비울 때도 다른 브랜치의 stash 를 잃지 않는다", async () => {
  const { dir } = await leaked();
  for (const n of [1, 2]) {
    await writeFile(join(dir, "app.ts"), `${n}\n`);
    assert.equal(git(dir, "stash").code, 0);
  }
  assert.equal(git(dir, "checkout", "-q", "--orphan", "alone").code, 0);
  assert.equal(git(dir, "rm", "-rfq", ".").code, 0);
  await commitBoth(dir, { "new.ts": "new\n" });
  const first = git(dir, "rev-parse", "HEAD").out.trim();
  assert.match(rust(["undo", "--last", "--purge"], dir).out, /alone is unborn now/);
  assert.notEqual(git(dir, "cat-file", "-e", first).code, 0);
  assert.equal(git(dir, "stash", "list").out.trim().split("\n").length, 2);
});

test("undo 는 브랜치의 워크스페이스에서 되돌리고, 거절하면 할 일을 알린다", async () => {
  const { dir } = await leaked();
  assert.equal(git(dir, "checkout", "-q", "-b", "topic").code, 0);
  await commitBoth(dir, { "topic.ts": "topic\n" });
  assert.match(rust(["undo", "--last"], dir).out, /^undid 1 op\(s\) in workspace topic\n/);
  const none = rust(["undo", "--last"], dir);
  assert.equal(none.code, 1);
  assert.match(none.err, /nothing was undone: workspace topic has no commit.*\n {2}a commit of the base view is undone there/);
  assert.match(rust(["undo", "--last", "--line", "main"], dir).out, /^undid 1 op\(s\) in base view\n/);

  const { dir: lines, repo, ops } = await sample();
  await repo.createLine("a;b");
  await writeFile(join(lines, "new"), "new\n");
  assert.equal(ts(["commit", "-m", "x", "--line", "a;b", "--allow-mass-delete"], lines).code, 0);
  assert.match(rust(["undo", "--last", "--line", "a;b"], lines).out, /run `avcs checkout 'a;b'`/);
  const shown = rust(["undo", "--purge", ops[0]!], lines);
  assert.equal(shown.code, 1);
  assert.match(shown.err, /undo it there first, with `--line (rel\/1|a;b)`/);
  assert.equal(await evicted(lines, ops[0]!), false);
  await writeFile(join(lines, ".avcs/pushed-ops.json"), JSON.stringify({ [ops[2]!]: ["http://h"] }));
  assert.match(rust(["undo", ops[2]!], lines).err, /\n {2}others may have them and build on them/);
});

test("bare 저장소의 폴더에서는 git 이 무시하는 파일이 없고, git 에 없는 내용은 말하지 않는다", async () => {
  const dir = fresh();
  await bothIn(dir);
  assert.equal(git(dir, "config", "core.bare", "true").code, 0);
  await writeFile(join(dir, "a"), "a\n");
  const made = rust(["commit", "-m", "x"], dir);
  assert.equal(made.code, 0, made.err);
  const done = rust(["undo", "--last", "--purge"], dir);
  assert.equal(done.code, 0, done.err);
  assert.doesNotMatch(done.out, /git:/);
});

test("worktree attach 는 저장소의 실제 경로를 적고, git 의 제외 목록을 지킨다", { skip: process.platform === "win32" }, async () => {
  const { dir } = await sample();
  const work = fresh();
  await mkdir(work);
  assert.equal(git(work, "init", "-q").code, 0);
  const link = fresh();
  await symlink(dir, link);
  const file = join(work, ".git/info/exclude");
  await mkdir(join(work, ".git/info"), { recursive: true });
  await writeFile(file, "mine");
  assert.equal(rust(["worktree", "attach", "--to", link], work).out, `attached → ${join(dir, ".avcs")}\n`);
  assert.match(await readFile(file, "utf8"), /^mine\n\n#[^\n]*\n\/\.avcs\n$/);
  // 제외 목록이 없어도 만든다.
  await rm(join(work, ".git/info"), { recursive: true });
  assert.equal(rust(["worktree", "attach", "--to", dir], work).code, 0);
  assert.match(await readFile(file, "utf8"), /^\/\.avcs$/m);
  assert.equal(rust(["worktree", "detach"], work).code, 0);

  // 끊긴 링크로는 쓰지 않는다.
  const nowhere = fresh();
  await symlink(nowhere, join(work, ".avcs"));
  assert.equal(rust(["worktree", "attach", "--to", dir], work).code, 1);
  await assert.rejects(stat(nowhere));
  await rm(join(work, ".avcs"));

  // 포인터로 적을 수 없는 경로는 거절한다.
  for (const name of ["a\nb", "end "]) {
    const odd = join(fresh(), name);
    await mkdir(odd, { recursive: true });
    assert.equal(rust(["init"], odd).code, 0);
    // 저장소의 경로가 그 이름으로 끝나게 한다.
    const store = join(odd, "..", `store${name}`);
    await cp(join(odd, ".avcs"), store, { recursive: true });
    await rm(join(odd, ".avcs"), { recursive: true });
    await symlink(store, join(odd, ".avcs"));
    const refused = rust(["worktree", "attach", "--to", odd], work);
    assert.equal(refused.code, 1, refused.out);
    assert.match(refused.err, /a pointer cannot hold the path/);
    await assert.rejects(stat(join(work, ".avcs")));
  }
});

test("shared 는 두 구현이 같은 설정을 쓴다", async () => {
  const { dir } = await sample();
  same(["shared"], dir);
  for (const args of [["add"], ["add", "../x"], ["add", "/x"], ["add", ".avcs/x"], ["add", "a", "--mode", "x"], ["rm"], ["rm", "--cache", "../x"], ["x"]]) {
    for (const by of [rust, ts]) assert.equal(by(["shared", ...args], dir).code, 1, args.join(" "));
  }
  const file = join(dir, ".avcs/shared-paths.json");
  await assert.rejects(stat(file));
  const both = async (args: string[]): Promise<void> => {
    const { rust: r, ts: t } = await sameOnCopies(["shared", ...args], dir);
    assert.equal(await readFile(join(r, ".avcs/shared-paths.json"), "utf8"), await readFile(join(t, ".avcs/shared-paths.json"), "utf8"));
    assert.equal(rust(["shared", ...args], dir).code, 0);
    same(["shared", "ls"], dir);
  };
  await both(["add", "deps/", "--key-from", "c.txt, none.txt,a.txt"]);
  await both(["add", "cache", "--mode", "copy"]);
  await both(["add", "deps", "--key-from", "a.txt,c.txt"]);
  await both(["rm", "none"]);
});

test("gc --shared 는 어느 뷰도 쓰지 않는 캐시만 지운다", async () => {
  const { dir, repo, ops } = await sample();
  await repo.setSharedPaths([{ path: "cache", mode: "copy" }, { path: "deps", keyFrom: ["a.txt", "c.txt"] }]);
  // 라인과 워크스페이스에서 쓰는 것은 남는다.
  const live = new Set<string>();
  const root = join(dir, ".avcs/shared");
  const link = async (view: string, workspace?: string): Promise<void> => {
    const { tree } = await repo.materialize(view, workspace ? { workspace } : undefined);
    for (const { key } of await repo.linkSharedPaths(fresh(), tree)) live.add(key);
  };
  for (const [text, scope] of [["l", { line: "rel/1" }], ["w", { workspace: "w" }]] as const) {
    const intentOid = await repo.createIntent({ title: "x", owner: "human:h" });
    const sessionOid = await repo.startSession({ intentOid, actor });
    await repo.proposeOperation({ sessionOid, intentOid, actor, target: { entityKind: "file", entityId: "a.txt" }, causalDeps: [ops[0]!], declaredPurpose: "x", body: { kind: "put_file", path: "a.txt", blobOid: await repo.putBlob(text) }, ...scope });
  }
  await link("main");
  await link("rel/1");
  await link("main", "w");
  assert.equal(live.size, 4);
  for (const dead of ["dead", "0".repeat(32)]) await mkdir(join(root, dead, "x"), { recursive: true });
  const outside = fresh();
  await mkdir(outside);
  await symlink(outside, join(root, "link"));
  assert.match(same(["gc", "--dry-run", "--shared"], dir).out, /would collect 2 shared cache/);
  assert.match(same(["gc", "--dry-run"], dir).out, /^[^\n]*\n$/);
  const { rust: r } = await sameOnCopies(["gc", "--shared"], dir);
  assert.deepEqual((await readdir(join(r, ".avcs/shared"))).sort(), [...live, "link"].sort());
  await sameOnCopies(["shared", "rm", "--cache", "dead"], dir);
  await sameOnCopies(["shared", "rm", "--cache", "none"], dir);

  // 설정을 읽을 수 없으면 쓰는 것을 모르니 지우지 않는다.
  await writeFile(join(dir, ".avcs/shared-paths.json"), "{");
  assert.equal(rust(["gc", "--shared"], dir).code, 1);
  assert.equal((await readdir(root)).length, 7);
});

test("공유 경로는 두 구현이 같은 캐시에 잇고 커밋에는 들지 않는다", async () => {
  const { dir, repo } = await sample();
  const intentOid = await repo.createIntent({ title: "x", owner: "human:h" });
  const sessionOid = await repo.startSession({ intentOid, actor });
  const write = async (path: string, text: string, workspace?: string): Promise<string> => repo.proposeOperation({
    sessionOid, intentOid, actor, target: { entityKind: "file", entityId: path }, causalDeps: await repo.store.listOids("operation"),
    declaredPurpose: "x", body: { kind: "put_file", path, blobOid: await repo.putBlob(text) }, ...(workspace ? { workspace } : {}),
  });
  // 공유하기 전에 커밋된 파일은 쓰지 않는다.
  await write("deps/old.txt", "old");
  await write("w.txt", "w", "w");
  await repo.setSharedPaths([{ path: "deps", keyFrom: ["none.txt", "a.txt"] }, { path: "sub/all" }, { path: "copied", keyFrom: ["a.txt"], mode: "copy" }]);
  const project = ["workspace", "project", "w"];
  const out = fresh();
  const first = same([...project, "--out", out], dir);
  assert.equal(first.code, 0);
  assert.match(first.out, /shared: deps → .*EMPTY/);
  assert.match(first.out, /absent from the view, hashed as empty: none\.txt/);
  assert.match(first.err, /1 recorded file/);
  await writeFile(join(out, "deps/lib.js"), "lib");
  await writeFile(join(out, "sub/all/x"), "x");
  assert.match(same([...project, "--out", out], dir).out, /shared: deps → .*\(ready\)/);

  // 앞 구현이 이은 것을 뒤의 구현이 알아본다. 키가 바뀌면 옮겨 잇는다.
  for (const [i, [a, b]] of ([[ts, rust], [rust, ts]] as const).entries()) {
    await write("a.txt", `new ${i}`);
    const one = a([...project, "--out", out], dir);
    assert.match(one.out, /shared: deps → .*EMPTY/);
    assert.deepEqual(b([...project, "--out", out], dir), one);
  }

  // checkout 도 잇고, 그 안의 파일은 커밋되지도 지워지지도 않는다.
  const linked = rust(["checkout"], dir);
  assert.equal(linked.code, 0);
  assert.match(linked.err, /shared: deps \(EMPTY — run your install once\)\n {2}keyFrom absent from the view/);
  await writeFile(join(dir, "deps/lib.js"), "lib");
  await writeFile(join(dir, "copied/lib.js"), "lib");
  assert.match(rust(["commit", "-m", "none"], dir).out, /nothing to commit/);
  await writeFile(join(dir, "c.txt"), "more");
  assert.match(rust(["commit", "-m", "one"], dir).out, /committed 1 change/);
  const tree = async (): Promise<string[]> => [...(await (await Repo.open(dir)).materialize("main")).tree.keys()].sort();
  assert.deepEqual(await tree(), ["a.txt", "b/한글.txt", "c.txt", "deps/old.txt"]);

  // 받은 뒤에 공유한 경로의 파일은, 폴더째 지워도 지운 것으로 커밋하지 않는다.
  const later = fresh();
  await mkdir(later);
  assert.equal(rust(["init"], later).code, 0);
  await mkdir(join(later, "deps"));
  await writeFile(join(later, "deps/a"), "a");
  await writeFile(join(later, "b"), "b");
  assert.equal(rust(["commit", "-m", "one"], later).code, 0);
  assert.equal(rust(["checkout"], later).code, 0);
  assert.equal(rust(["shared", "add", "deps"], later).code, 0);
  await rm(join(later, "deps"), { recursive: true });
  await writeFile(join(later, "b"), "changed");
  assert.match(rust(["commit", "-m", "two"], later).out, /committed 1 change/);
  assert.deepEqual([...(await (await Repo.open(later)).materialize("main")).tree.keys()].sort(), ["b", "deps/a"]);

  // 더는 공유하지 않아도, 쓰지 않았던 파일을 지운 것으로 보지 않는다.
  assert.equal(rust(["shared", "rm", "deps"], dir).code, 0);
  await rm(join(dir, "deps"));
  rust(["commit", "-m", "two"], dir);
  assert.deepEqual(await tree(), ["a.txt", "b/한글.txt", "c.txt", "deps/old.txt"]);

  // 가져온 폴더에서도 공유 경로는 빼고 본다.
  const from = fresh();
  await mkdir(join(from, "copied"), { recursive: true });
  await writeFile(join(from, "copied/x"), "x");
  await writeFile(join(from, "a.txt"), "imported");
  assert.equal(rust(["import", from], dir).code, 0);
  assert.ok((await tree()).every((path) => !path.startsWith("copied")));

  // 설정을 읽을 수 없으면 아무것도 하지 않는다.
  await writeFile(join(dir, ".avcs/shared-paths.json"), "{");
  for (const args of [["checkout"], ["commit", "-m", "x"], ["import", from], project]) assert.equal(rust(args, dir).code, 1, args.join(" "));
});

test("커밋되는 저장소에서도 공유 경로의 캐시는 git 에 들지 않는다", async () => {
  const dir = fresh();
  await mkdir(dir);
  assert.equal(rust(["init", "--mode", "committed"], dir).code, 0);
  const file = join(dir, ".avcs/.gitignore");
  const whole = await readFile(file, "utf8");
  await writeFile(file, whole.replace("/shared/\n", ""));
  assert.equal(rust(["checkout"], dir).code, 0);
  assert.doesNotMatch(await readFile(file, "utf8"), /shared/);
  assert.equal(rust(["shared", "add", "deps"], dir).code, 0);
  for (const args of [["checkout"], ["workspace", "project", "w"]]) {
    await writeFile(file, whole.replace("/shared/\n", ""));
    for (const _ of [1, 2]) assert.equal(rust(args, dir).code, 0);
    assert.equal(await readFile(file, "utf8"), `${whole.replace("/shared/\n", "")}/shared/\n`);
  }
  // 줄이 끝나지 않은 파일에도 한 줄로 더한다.
  await writeFile(file, "/mine");
  assert.equal(rust(["checkout"], dir).code, 0);
  assert.equal(await readFile(file, "utf8"), "/mine\n/shared/\n");
  // 이 기기에만 있는 저장소는 이미 모두 무시한다.
  const alone = fresh();
  await mkdir(alone);
  assert.equal(rust(["init"], alone).code, 0);
  const own = await readFile(join(alone, ".avcs/.gitignore"), "utf8");
  for (const args of [["shared", "add", "deps"], ["checkout"]]) assert.equal(rust(args, alone).code, 0);
  assert.equal(await readFile(join(alone, ".avcs/.gitignore"), "utf8"), own);
});

test("키 파일은 --force 없이 다른 것으로 바뀌지 않는다", async () => {
  const { dir } = await sample();
  const home = { AVCS_CONFIG_HOME: fresh() };
  const at = join(home.AVCS_CONFIG_HOME, "private", "ai:i.json");
  const [one, other] = [fresh(), fresh()];
  for (const file of [one, other]) await writeFile(file, JSON.stringify({ actorId: "ai:i", privateKey: generateKeypair().privateKey }));
  const key = async (file: string): Promise<unknown> => JSON.parse(await readFile(file, "utf8")).privateKey;

  assert.equal(rust(["key", "import", one], dir, home).code, 0);
  const held = await readFile(at, "utf8");
  assert.equal(rust(["key", "import", one], dir, home).code, 0);
  const refused = rust(["key", "import", other], dir, home);
  assert.equal(refused.code, 1);
  assert.match(refused.err, /nothing was imported: .*--force/);
  assert.match(refused.err, /or keep both, [^]*\n {4}AVCS_CONFIG_HOME=[^]*\n {4}then run every avcs command/);
  assert.equal(await readFile(at, "utf8"), held);
  assert.equal(rust(["key", "import", other, "--force"], dir, home).code, 0);
  assert.equal(await key(at), await key(other));
  assert.deepEqual(await readdir(join(at, "..")), ["ai:i.json"]);
  if (process.platform !== "win32") assert.equal((await stat(at)).mode & 0o777, 0o600);

  // 읽을 수 없는 키 파일도 그대로 둔다.
  await writeFile(at, "{");
  for (const args of [["import", one], ["provision", "ai:i"]]) {
    assert.equal(rust(["key", ...args], dir, home).code, 1, args[0]);
    assert.equal(await readFile(at, "utf8"), "{", args[0]);
  }
  await rm(at);
  await mkdir(join(dir, ".avcs", "private"), { recursive: true });
  await writeFile(join(dir, ".avcs", "private", "ai:i.json"), "{");
  assert.equal(rust(["key", "provision", "ai:i"], dir, home).code, 1);
  assert.deepEqual(await readdir(join(at, "..")), []);

  // 링크가 가리키는 파일은 바뀌지 않는다.
  await symlink(one, at);
  const target = await readFile(one, "utf8");
  assert.equal(rust(["key", "import", other, "--force"], dir, home).code, 0);
  assert.equal(await readFile(one, "utf8"), target);
  assert.equal(await key(at), await key(other));
});

test("root 키로 멤버를 임명하고 폐기한다", async () => {
  const dir = (await sample()).dir;
  const [home, away] = [{ AVCS_CONFIG_HOME: fresh() }, { AVCS_CONFIG_HOME: fresh() }];
  const keys = fresh();
  await mkdir(keys);
  const root = join(keys, "root.pem");
  const go = (args: string[], who = home): Ran => rust(args, dir, who);
  const ok = (args: string[], who = home): Ran => {
    const ran = go(args, who);
    assert.deepEqual([ran.code, args.join(" ")], [0, args.join(" ")], ran.err);
    return ran;
  };

  // root 키는 저장소 밖에만 만들고, 있는 파일을 덮지 않는다.
  for (const inside of ["root.pem", ".avcs/root.pem", "src/../root.pem"]) assert.equal(go(["root", "new", inside]).code, 1, inside);
  ok(["root", "new", root]);
  if (process.platform !== "win32") assert.equal((await stat(root)).mode & 0o777, 0o600);
  const made = await readFile(root, "utf8");
  assert.equal(go(["root", "new", root]).code, 1);
  assert.equal(await readFile(root, "utf8"), made);
  assert.ok(!ok(["root", "ls"]).out.includes(made.split("\n")[1]!));

  // 등록하지 않은 root 로는 임명하지 못한다.
  ok(["key", "provision", "human:h"]);
  const appoint = ["member", "add", "human:h", "--role", "maintainer", "--root-key", root];
  assert.match(go(appoint).err, /does not trust the root key/);
  ok(["root", "add", `${root}.pub`]);
  assert.match(ok(appoint).out, /human:h is a maintainer here/);

  // 다른 기기의 사람은 공개키를 보낸다. 저장소에 적힌 키는 쓰지 않는다.
  ok(["key", "provision", "human:k"], away);
  assert.match(go(["member", "add", "human:k", "--role", "reviewer", "--root-key", root]).err, /no key of human:k/);
  const sent = join(keys, "k.pub");
  const shown = ok(["key", "show", "human:k"], away).out;
  assert.match(shown, /^-----BEGIN PUBLIC KEY-----\n[^\n]+\n-----END PUBLIC KEY-----\n$/);
  await writeFile(sent, shown);
  ok(["member", "add", "human:k", "--role", "reviewer", "--root-key", root, "--public-key", sent]);
  assert.match(ok(["member", "ls"]).out, /members \(2\):\n {2}human:h {2}maintainer {2}key [0-9a-f]{64}\n {2}human:k {2}reviewer /);
  // TS 도 그 멤버를 안다.
  const reopened = await Repo.open(dir);
  assert.deepEqual([await reopened.roleOf("human:h"), await reopened.roleOf("human:k")], ["maintainer", "reviewer"]);

  for (const bad of [["--role", "king"], ["--role"], []]) assert.equal(go(["member", "add", "x", ...bad, "--root-key", root]).code, 1);
  assert.equal(go(["member", "add", "human:h", "--role", "admin"]).code, 1);
  assert.equal(go(["member", "add", "human:h", "--role", "admin", "--root-key", sent]).code, 1);

  assert.match(go(["member", "revoke", "nobody", "--root-key", root]).err, /nothing was revoked/);
  assert.match(ok(["member", "revoke", "human:k", "--root-key", root]).out, /counts no more/);
  const left = ok(["member", "ls"]).out;
  assert.match(left, /members \(1\):[^]*revoked keys \(1\):\n {2}human:k/);
  assert.match(go(["member", "add", "human:k", "--role", "reader", "--root-key", root, "--public-key", sent]).err, /was revoked/);
  assert.equal(await (await Repo.open(dir)).roleOf("human:k"), "reader");
});

test("root 키를 바꿀 때 폐기를 새 키로 다시 서명한다", async () => {
  const dir = (await sample()).dir;
  const home = { AVCS_CONFIG_HOME: fresh() };
  const keys = fresh();
  await mkdir(keys);
  const [old, next] = [join(keys, "old.pem"), join(keys, "next.pem")];
  const go = (...args: string[]): Ran => rust(args, dir, home);
  const ok = (...args: string[]): Ran => {
    const ran = go(...args);
    assert.equal(ran.code, 0, `${args.join(" ")}: ${ran.err}`);
    return ran;
  };
  for (const file of [old, next]) ok("root", "new", file);
  const print = async (file: string): Promise<string> => {
    const { createHash, createPublicKey } = await import("node:crypto");
    return createHash("sha256").update(createPublicKey(await readFile(file, "utf8")).export({ type: "spki", format: "der" })).digest("hex");
  };
  ok("root", "add", `${old}.pub`);
  for (const id of ["human:a", "human:b"]) {
    ok("key", "provision", id);
    ok("member", "add", id, "--role", "admin", "--root-key", old);
  }
  ok("member", "revoke", "human:a", "--root-key", old);
  await new Promise((r) => setTimeout(r, 20));
  ok("root", "add", `${next}.pub`);

  const oldPrint = (await print(old)).slice(0, 16);
  assert.match(go("root", "rm", oldPrint).err, /avcs member resign/);
  const signed = ok("member", "resign", "--root-key", next).out;
  // 임명은 저절로 넘어가지 않는다.
  assert.match(signed, /signed membership_\w+ {2}revokes "human:a" \(admin\) {2}key /);
  assert.match(signed, /check each of them[^]*appoints "human:b" \(admin\) {2}key /);
  assert.match(ok("member", "resign", "--root-key", next).out, /nothing to sign again/);
  // 덜 앞서는 키로는 바뀌지 않는다.
  const revocation = /signed (membership_\w+)/.exec(signed)![1]!;
  assert.match(go("member", "resign", revocation, "--root-key", old).err, /preferred/);
  assert.equal(go("member", "resign", "membership_00", "--root-key", next).code, 1);

  ok("root", "rm", oldPrint);
  const after = go("member", "ls").out;
  assert.match(after, /members \(0\):[^]*revoked keys \(1\):\n {2}human:a/);
  ok("member", "add", "human:b", "--role", "admin", "--root-key", next);
  assert.match(go("member", "ls").out, /members \(1\):\n {2}human:b/);
});

test("admin 이 서명하지 않은 redaction 이 있으면 멤버를 정할 때 알린다", async () => {
  const s = await sample();
  const home = { AVCS_CONFIG_HOME: fresh() };
  const root = fresh();
  await s.repo.store.put({ type: "redaction", blobOid: await s.repo.putBlob("x"), sha256: "0", length: 1, reason: "r", by: "human:h", createdAt: "2026-01-01T00:00:00.000Z" } as unknown as AnyObject);
  assert.equal(rust(["root", "new", root], s.dir, home).code, 0);
  assert.match(rust(["root", "add", `${root}.pub`], s.dir, home).err, /1 redaction\(s\) here are not signed by an admin/);
  assert.equal(rust(["key", "provision", "human:h"], s.dir, home).code, 0);
  const made = rust(["member", "add", "human:h", "--role", "admin", "--root-key", root], s.dir, home);
  assert.equal(made.code, 0);
  assert.match(made.err, /has to redact the same content again/);

  // admin 이 서명한 것은 세지 않는다.
  const admin = (await json(home.AVCS_CONFIG_HOME, "private", "human:h.json")).privateKey as string;
  const redaction = { type: "redaction", blobOid: await s.repo.putBlob("y"), sha256: "0", length: 1, reason: "r", by: "human:h", createdAt: "2026-01-01T00:00:00.000Z" };
  await s.repo.store.put({ ...redaction, sig: { keyId: "human:h", alg: "ed25519", sig: signMessage(admin, computeOid("redaction", redaction)) } } as unknown as AnyObject);
  assert.equal(rust(["key", "provision", "human:i"], s.dir, home).code, 0);
  const more = rust(["member", "add", "human:i", "--role", "reader", "--root-key", root], s.dir, home);
  assert.equal(more.code, 0);
  assert.match(more.err, /(^|\D)1 redaction\(s\) here are not signed by an admin/);
});

test("저장소의 private/ 에 그 이름의 키가 있으면 key show 와 member add 는 멈춘다", async () => {
  const [mine, other] = [generateKeypair(), generateKeypair()];
  const id = "human:h";
  const text = (key: { privateKey: string }): string => JSON.stringify({ actorId: id, privateKey: key.privateKey });
  // [이 기기의 키, 저장소의 파일, 안내, 저장소의 키가 자기 것인지]
  const cases: [typeof mine | null, string, RegExp, boolean][] = [
    [mine, text(other), /holds another one/, false],
    [other, text(mine), /holds another one/, true],
    [mine, text(mine), /holds the same key/, false],
    [null, text(mine), /if you made this key/, true],
    [mine, "x", /cannot be read as a key/, false],
  ];
  for (const [device, inStore, told, isMine] of cases) {
    const dir = (await sample()).dir;
    const home = { AVCS_CONFIG_HOME: fresh() };
    const go = (...args: string[]): Ran => rust(args, dir, home);
    const ok = (...args: string[]): Ran => {
      const ran = go(...args);
      assert.equal(ran.code, 0, `${args.join(" ")}: ${ran.err}`);
      return ran;
    };
    const [root, sent] = [fresh(), fresh()];
    ok("root", "new", root);
    ok("root", "add", `${root}.pub`);
    if (device) {
      await writeFile(sent, text(device));
      ok("key", "import", sent);
    }
    const held = join(dir, ".avcs", "private", `${id}.json`);
    await mkdir(join(dir, ".avcs", "private"), { recursive: true });
    await writeFile(held, inStore);
    const add = ["member", "add", id, "--role", "admin", "--root-key", root];
    for (const args of [["key", "show", id], add]) {
      const refused = go(...args);
      assert.deepEqual([refused.code, refused.out], [1, ""], args.join(" "));
      assert.match(refused.err, told);
      assert.ok(refused.err.includes(held));
    }
    assert.match(ok("member", "ls").out, /members \(0\)/);

    // 안내대로 하면 자기 키로 된다.
    if (isMine) ok("key", "import", held, ...(device ? ["--force"] : []));
    await rm(held);
    assert.equal(ok("key", "show", id).out.trim(), mine.publicKey.trim());
    ok(...add);
    const [made] = (await Promise.all((await (await Repo.open(dir)).store.listOids("membership")).map(async (oid) => (await Repo.open(dir)).store.get(oid)))) as unknown as Record<string, unknown>[];
    assert.equal((made!.publicKey as string).trim(), mine.publicKey.trim());

    // 받은 공개키로 임명하는 것은 그 파일과 상관없다.
    await writeFile(held, text(other));
    await writeFile(sent, mine.publicKey);
    ok(...add, "--public-key", sent);
  }
});

test("이 기기의 키로만 서명하고, 저장소의 키를 옮기지 않는다", async () => {
  const [mine, other] = [generateKeypair(), generateKeypair()];
  const id = "human:h";
  const text = (key: { privateKey: string }): string => JSON.stringify({ actorId: id, privateKey: key.privateKey });
  const s = await sample();
  const root = { keyId: "root", ...generateKeypair() };
  const rootFile = fresh();
  await writeFile(rootFile, root.publicKey);
  const people = { "ai:a": generateKeypair(), "ai:b": generateKeypair(), [id]: mine };
  for (const [actorId, { publicKey }] of Object.entries(people)) {
    await s.repo.registerMembership({ actorId, publicKey, role: actorId === id ? "admin" : "proposer", actorKind: "ai_agent", root });
  }
  const signed = (by: "ai:a" | "ai:b") => ({ by, signWith: { keyId: by, privateKey: people[by].privateKey } });
  const [a] = await contested({ ...s, ops: [] }, [signed("ai:a"), signed("ai:b")]);
  // [이 기기의 키, 저장소의 파일, 안내]. 안내가 없으면 서명한다.
  const cases: [typeof mine | null, string | null, RegExp | null][] = [
    [null, text(mine), /if you made this key/],
    [null, "x", /cannot be read as a key/],
    [mine, text(other), /holds another one/],
    [mine, "x", /cannot be read as a key/],
    [mine, text(mine), null],
    [mine, null, null],
  ];
  for (const [device, inStore, told] of cases) {
    const dir = await copyOf(s.dir);
    const home = { AVCS_CONFIG_HOME: fresh() };
    const go = (...args: string[]): Ran => rust(args, dir, home);
    assert.equal(go("root", "add", rootFile).code, 0);
    const conflict = /● (\S+)/.exec(go("conflicts").out)![1]!;
    const point = /checkpoint_[0-9a-f]+/.exec(go("checkpoint").out)![0];
    const file = fresh();
    if (device) {
      await writeFile(file, text(device));
      assert.equal(go("key", "import", file).code, 0);
    }
    if (inStore) {
      await mkdir(join(dir, ".avcs", "private"), { recursive: true });
      await writeFile(join(dir, ".avcs", "private", `${id}.json`), inStore);
    }
    const { store } = await Repo.open(dir);
    const before = (await store.listOids()).length;
    const commands = [["key", "provision", id], ["approve", point, "--replaces", "none", "--as", id], ["decide", conflict, "--choose", a!, "--as", id]];
    for (const args of commands) {
      const ran = go(...args);
      const what = `${args.slice(0, 2).join(" ")} ${told}: ${ran.err}`;
      assert.equal(ran.code, told ? 1 : 0, what);
      if (told) assert.match(ran.err, told, what);
      if (told) assert.equal(ran.out, "", what);
    }
    // 이 기기의 키는 그대로다.
    const held = await readFile(join(home.AVCS_CONFIG_HOME, "private", `${id}.json`), "utf8").catch(() => null);
    assert.equal(held && JSON.parse(held).privateKey, device && device.privateKey);
    const written = (await store.listOids()).length - before;
    assert.equal(written, told ? 0 : 2);
    for (const type of ["approval", "decision"] as const) {
      const oids = await store.listOids(type);
      assert.equal(oids.length, told ? 0 : 1);
      for (const oid of oids) {
        const { sig } = await store.get(oid) as unknown as { sig: { sig: string } };
        assert.ok(verifyMessage(mine.publicKey, oid, sig.sig));
      }
    }
  }

  // 이름이 없으면 이 기기의 키 가운데서만 고른다.
  const dir = await copyOf(s.dir);
  const home = { AVCS_CONFIG_HOME: fresh() };
  assert.equal(rust(["root", "add", rootFile], dir, home).code, 0);
  const conflict = /● (\S+)/.exec(rust(["conflicts"], dir, home).out)![1]!;
  await mkdir(join(dir, ".avcs", "private"), { recursive: true });
  await writeFile(join(dir, ".avcs", "private", "human:x.json"), text(other));
  assert.match(rust(["decide", conflict, "--choose", a!], dir, home).err, /no actor identity/);
  const file = fresh();
  await writeFile(file, text(mine));
  assert.equal(rust(["key", "import", file], dir, home).code, 0);
  const decided = rust(["decide", conflict, "--choose", a!], dir, home);
  assert.match(decided.out, /settled by human:h/, decided.err);
});

test("저장소의 키는 다른 저장소에서도 이 기기의 키가 되지 않는다", async () => {
  const s = await sample();
  const root = { keyId: "root", ...generateKeypair() };
  const rootFile = fresh();
  await writeFile(rootFile, root.publicKey);
  const id = "human:h";
  const inRepo = generateKeypair();
  const people = { "ai:a": generateKeypair(), "ai:b": generateKeypair(), [id]: inRepo };
  for (const [actorId, { publicKey }] of Object.entries(people)) {
    await s.repo.registerMembership({ actorId, publicKey, role: actorId === id ? "admin" : "proposer", actorKind: "ai_agent", root });
  }
  const signed = (by: "ai:a" | "ai:b") => ({ by, signWith: { keyId: by, privateKey: people[by].privateKey } });
  const [a] = await contested({ ...s, ops: [] }, [signed("ai:a"), signed("ai:b")]);
  await mkdir(join(s.dir, ".avcs", "private"), { recursive: true });
  await writeFile(join(s.dir, ".avcs", "private", `${id}.json`), JSON.stringify({ actorId: id, privateKey: inRepo.privateKey }));
  const other = (await sample()).dir;

  // 명령마다 새 기기에서, 이름을 줄 때와 주지 않을 때.
  for (const command of ["provision", "decide", "approve", "commit"]) {
    for (const as of command === "provision" ? [[]] : [["--as", id], []]) {
      const dir = await copyOf(s.dir);
      const home = { AVCS_CONFIG_HOME: fresh() };
      const go = (...args: string[]): Ran => rust(args, dir, home);
      assert.equal(go("root", "add", rootFile).code, 0);
      const conflict = /● (\S+)/.exec(go("conflicts").out)![1]!;
      const point = /checkpoint_[0-9a-f]+/.exec(go("checkpoint").out)![0];
      const args = {
        provision: ["key", "provision", id],
        decide: ["decide", conflict, "--choose", a!, ...as],
        approve: ["approve", point, "--replaces", "none", ...as],
        commit: ["commit", "-m", "x", ...(as.length ? ["--author", id] : [])],
      }[command]!;
      const what = args.join(" ");
      assert.equal(go(...args).code, 1, what);
      const shown = rust(["key", "show", id], other, home);
      assert.deepEqual([shown.code, shown.out], [1, ""], what);
      assert.match(shown.err, /no local signing key/, what);
      assert.match(rust(["key", "ls"], other, home).out, /signable on this machine \(0\):/, what);
    }
  }
});

test("이름을 주지 않았고 저장소에만 키가 있으면 commit 과 import 는 멈춘다", async () => {
  const [mine, other] = [generateKeypair(), generateKeypair()];
  const id = "human:h";
  const base = (await sample()).dir;
  assert.equal(rust(["checkout"], base).code, 0);
  const source = fresh();
  await mkdir(source);
  for (const at of [base, source]) await writeFile(join(at, "new.txt"), "new\n");
  const text = (key: { privateKey: string }): string => JSON.stringify({ actorId: id, privateKey: key.privateKey });
  await mkdir(join(base, ".avcs", "private"), { recursive: true });
  const held = join(".avcs", "private", `${id}.json`);
  await writeFile(join(base, held), text(mine));

  for (const command of [["commit", "-m", "x"], ["import", source, "-m", "x"]]) {
    const dir = await copyOf(base);
    const home = { AVCS_CONFIG_HOME: fresh() };
    const { store } = await Repo.open(dir);
    const before = await store.listOids();
    const go = (...args: string[]): Ran => rust(args, dir, home);
    for (const named of [[], ["--author", id]]) {
      const what = [...command, ...named].join(" ");
      const refused = go(...command, ...named);
      assert.deepEqual([refused.code, refused.out], [1, ""], what);
      assert.match(refused.err, /has a key of human:h in .*nothing was done\n.*if you made this key/, what);
      assert.deepEqual(await store.listOids(), before, what);
    }
    // 다른 이름을 주면 그 이름으로 쓴다. 키가 없으니 서명은 없다.
    const written = async (at: string): Promise<Operation[]> => {
      const known = new Set(before);
      const ops = await (await Repo.open(at)).store.collect<Operation>("operation");
      return ops.filter((o) => !known.has(o.oid!));
    };
    const named = await copyOf(dir);
    assert.equal(rust([...command, "--author", "ai:z"], named, home).code, 0);
    for (const o of await written(named)) assert.deepEqual([o.actor.id, o.sig], ["ai:z", undefined]);

    // 안내대로 옮기면 이름을 주지 않아도 그 키로 서명한다.
    assert.equal(go("key", "import", join(dir, held)).code, 0);
    await rm(join(dir, held));
    const done = go(...command);
    assert.equal(done.code, 0, done.err);
    const ops = await written(dir);
    assert.ok(ops.length > 0);
    for (const o of ops) {
      assert.equal(o.actor.id, id);
      assert.ok(verifyMessage(mine.publicKey, o.oid!, o.sig!.sig));
    }
  }

  // 이 기기에 다른 사람의 키가 하나 있으면 그 사람이 쓴다.
  const home = { AVCS_CONFIG_HOME: fresh() };
  const file = fresh();
  await writeFile(file, JSON.stringify({ actorId: "human:o", privateKey: other.privateKey }));
  assert.equal(rust(["key", "import", file], base, home).code, 0);
  assert.equal(rust(["commit", "-m", "x"], base, home).code, 0);
  const authors = (await (await Repo.open(base)).store.collect<Operation>("operation")).map((o) => o.actor.id);
  assert.ok(authors.includes("human:o") && !authors.includes(id) && !authors.includes("human:cli"));
  // 여럿 있어 고를 수 없으면 전처럼 이름 없이 쓴다.
  await writeFile(file, JSON.stringify({ actorId: "human:p", privateKey: other.privateKey }));
  assert.equal(rust(["key", "import", file], base, home).code, 0);
  await writeFile(join(base, "new.txt"), "again\n");
  assert.equal(rust(["commit", "-m", "y"], base, home).code, 0);
  const last = (await (await Repo.open(base)).store.collect<Operation>("operation")).filter((o) => o.actor.id === "human:cli");
  assert.deepEqual(last.map((o) => o.sig), [undefined]);
});

test("저장소마다 키가 다르면 안내대로 해서 두 키를 모두 쓴다", { skip: process.platform === "win32" }, async () => {
  const id = "human:o'b $(x)";
  const bin = fresh();
  await mkdir(bin);
  await symlink(RUST, join(bin, "avcs"));
  const text = (key: { privateKey: string }): string => JSON.stringify({ actorId: id, privateKey: key.privateKey });
  // 이 기기에 첫 저장소의 키가 있을 때와, 키가 저장소에만 있을 때.
  for (const onDevice of [true, false]) {
    const home = { AVCS_CONFIG_HOME: `${fresh()} it's` };
    const repos: { dir: string; file: string; key: ReturnType<typeof generateKeypair>; env: Record<string, string> }[] = [];
    for (let i = 0; i < 2; i++) {
      const { dir: from, repo } = await sample();
      const [key, root] = [generateKeypair(), { keyId: "root", ...generateKeypair() }];
      await repo.registerMembership({ actorId: id, publicKey: key.publicKey, role: "maintainer", actorKind: "human", root });
      const dir = `${fresh()} it's`;
      await cp(from, dir, { recursive: true });
      const [file, rootFile] = [join(dir, ".avcs", "private", `${id}.json`), fresh()];
      await mkdir(join(file, ".."), { recursive: true });
      await writeFile(file, text(key));
      await writeFile(rootFile, root.publicKey);
      assert.equal(rust(["root", "add", rootFile], dir, home).code, 0);
      assert.equal(rust(["checkout"], dir, home).code, 0);
      repos.push({ dir, file, key, env: home });
    }
    if (onDevice) {
      const copy = fresh();
      await writeFile(copy, text(repos[0]!.key));
      assert.equal(rust(["key", "import", copy], repos[0]!.dir, home).code, 0);
    }
    const shell = (command: string, dir: string): Ran => run("sh", ["-c", command], dir, { ...home, PATH: `${bin}:${process.env.PATH}` });

    for (const [i, repo] of repos.entries()) {
      const { dir, file } = repo;
      const { err } = rust(["key", "show", id], dir, home);
      assert.ok(!err.includes("\\n"), err);
      if (i === 0) {
        const move = /`(avcs key import .*?)` and delete/.exec(err)?.[1];
        assert.equal(move === undefined, onDevice, err);
        if (move) assert.equal(shell(move, dir).code, 0, move);
        if (move) assert.match(err, /if you have another key for other repos, do this instead:\n {4}AVCS_CONFIG_HOME=/);
      } else {
        assert.match(err, /holds another one[^]*if you made both, keep both:\n[^]*first keep a copy of .* --force/);
        // 바로 가져와도 같은 길을 알려 준다.
        const refused = rust(["key", "import", file], dir, home).err;
        const commands = (said: string): string[] => said.split("\n").filter((line) => line.startsWith("    AVCS_CONFIG_HOME="));
        const [take, trust, ...more] = commands(err);
        assert.deepEqual([commands(refused), more], [[take, trust], []]);
        for (const said of [err, refused]) {
          assert.ok(said.includes(`then delete ${file} and run every avcs command`), said);
          assert.match(said, /It must be outside of the repo and of every directory that you commit from/);
        }
        assert.equal(shell(take!, dir).code, 0, take);
        repo.env = { AVCS_CONFIG_HOME: shell(`${take!.trim().split(" avcs ")[0]}; printf %s "$AVCS_CONFIG_HOME"`, dir).out };
        assert.ok(!repo.env.AVCS_CONFIG_HOME!.startsWith(dir));
        // root 키는 폴더마다 다시 등록해야 한다.
        assert.match(rust(["root", "ls"], dir, repo.env).out, /\(0\)/);
        assert.match(rust(["member", "ls"], dir, repo.env).err, /trusts no root key/);
        assert.equal(shell(trust!, dir).code, 0, trust);
        assert.match(rust(["root", "ls"], dir, repo.env).out, /\(1\)/);
      }
      await rm(file);
    }
    for (const { dir, key, env } of repos) {
      assert.equal(rust(["key", "show", id], dir, env).out.trim(), key.publicKey.trim());
      assert.match(rust(["member", "ls"], dir, env).out, /members \(1\)/);
      await writeFile(join(dir, "new.txt"), "new\n");
      const done = rust(["commit", "-m", "x", "--author", id], dir, env);
      assert.equal(done.code, 0, done.err);
      const mine = (await (await Repo.open(dir)).store.collect<Operation>("operation")).filter((o) => o.actor.id === id);
      assert.ok(mine.length > 0);
      for (const o of mine) assert.ok(verifyMessage(key.publicKey, o.oid!, o.sig!.sig));
    }
  }
});

test("안내에 나오는 명령은 그대로 붙여 넣을 수 있다", { skip: process.platform === "win32" }, async () => {
  const { dir } = await sample();
  const id = "human:o'b $(x)";
  const [home, bin, at] = [{ AVCS_CONFIG_HOME: fresh() }, fresh(), `${fresh()} it's`];
  for (const made of [bin, at]) await mkdir(made);
  await symlink(RUST, join(bin, "avcs"));
  const shell = (command: string): Ran => run("sh", ["-c", command], dir, { ...home, PATH: `${bin}:${process.env.PATH}` });
  const root = join(at, "root");
  const next = /next: (avcs root add .*)/.exec(rust(["root", "new", root], dir, home).out)![1]!;
  assert.equal(shell(next).code, 0, next);
  const show = /`(avcs key show .*?)` says/.exec(rust(["member", "add", id, "--role", "reader", "--root-key", root], dir, home).err)![1]!;
  const point = /checkpoint_[0-9a-f]+/.exec(rust(["checkpoint"], dir, home).out)![0];
  const refused = rust(["approve", point, "--request-changes", "--as", id], dir, home).err;
  const provision = /`(avcs key provision .*?)`\n/.exec(refused)![1]!;
  assert.ok(shell(show).err.includes(`no local signing key for ${id}`));
  assert.ok(shell(provision).out.includes(`provisioned signing key for ${id} `));
  assert.match(shell(show).out, /BEGIN PUBLIC KEY/);

  // 뷰와 작업 공간의 이름도 감싼다.
  const s = await sample();
  const [mine] = await contested(s, [{ by: "ai:a" }, { by: "ai:b" }]);
  const go = (...args: string[]): Ran => rust(args, s.dir, home);
  const inShell = (command: string): Ran => run("sh", ["-c", command], s.dir, { ...home, PATH: `${bin}:${process.env.PATH}` });
  const odd = "it's $(x)";
  await s.repo.createView(odd, { includeStatuses: ["accepted"] });
  for (const scope of [["--workspace", odd], [odd]]) {
    const review = /run `(avcs conflicts .*)` to review/.exec(go("status", ...scope).out)![1]!;
    assert.deepEqual(inShell(review), go("conflicts", ...scope), review);
  }
  const conflict = /● (\S+)/.exec(go("conflicts").out)![1]!;
  const other = `${id}2`;
  const make = /`(avcs key provision .*?)`\n/.exec(go("decide", conflict, "--as", other).err)![1]!;
  assert.ok(inShell(make).out.includes(`provisioned signing key for ${other} `), make);
  const decided = go("decide", conflict, "--as", other, "--choose", mine!);
  assert.equal(decided.code, 0, decided.err);
  assert.ok(decided.out.includes(`avcs land --as 'human:o'\\''b $(x)2'`), decided.out);

  assert.equal(go("root", "add", `${root}.pub`).code, 0);
  assert.equal(go("member", "add", id, "--role", "reviewer", "--root-key", root).code, 0);
  const second = /checkpoint_[0-9a-f]+/.exec(go("checkpoint").out)![0];
  const again = /`(avcs approve .*)`/.exec(go("approve", second, "--view", odd, "--replaces", second, "--as", id).err)![1]!;
  const seen = inShell(again);
  assert.ok(seen.out.includes(`head of ${odd} now: none`), again + seen.err);
  const approve = /To approve: (avcs approve .*)/.exec(seen.out)![1]!;
  assert.equal(inShell(`${approve} --as '${id.replaceAll("'", "'\\''")}'`).code, 0, approve);
});

test("key import 는 이름이 서로 다르면 아무것도 쓰지 않는다", async () => {
  const { dir } = await sample();
  const home = { AVCS_CONFIG_HOME: fresh() };
  const machine = join(home.AVCS_CONFIG_HOME, "private");
  const from = fresh();
  await mkdir(from);
  const put = async (name: string, actorId: string | undefined): Promise<string> => {
    await writeFile(join(from, name), JSON.stringify({ actorId, privateKey: generateKeypair().privateKey }));
    return join(from, name);
  };
  assert.equal(rust(["key", "import", await put("human:boss.json", "human:boss")], dir, home).code, 0);
  const state = async (): Promise<string[]> => [
    ...await readdir(machine), await readFile(join(machine, "human:boss.json"), "utf8"), ...await readdir(join(dir, ".avcs", "keys")),
  ];
  const before = await state();
  const [renamed, plainName, silent] = [await put("human:h.json", "human:boss"), await put("key", "human:boss"), await put("k.json", undefined)];
  const store = join((await sample()).dir, ".avcs");
  await mkdir(join(store, "private"), { recursive: true });
  await cp(renamed, join(store, "private", "human:h.json"));
  for (const args of [[renamed], [renamed, "--as", "human:h"], [renamed, "--as", "human:boss"], [plainName, "--as", "human:h"], [store], [store, "--as", "human:h"]]) {
    for (const force of [[], ["--force"]]) {
      const refused = rust(["key", "import", ...args, ...force], dir, home);
      const what = [...args, ...force].join(" ");
      assert.deepEqual([refused.code, refused.out], [1, ""], what);
      assert.match(refused.err, /nothing was imported: .* key of human:boss, but .* says human:h\n/, what);
      assert.deepEqual(await state(), before, what);
    }
  }
  // 이름이 맞거나 파일에 이름이 없으면 전과 같다.
  assert.equal(rust(["key", "import", plainName, "--as", "human:boss", "--force"], dir, home).code, 0);
  assert.equal(rust(["key", "import", silent, "--as", "human:n"], dir, home).code, 0);
  assert.deepEqual(await readdir(machine).then((all) => all.sort()), ["human:boss.json", "human:n.json"]);
});

test("키로 읽히지 않는 파일은 서명할 수 있는 키로 세지 않고, 할 일을 알린다", async () => {
  const { dir } = await sample();
  assert.equal(rust(["checkout"], dir).code, 0);
  await writeFile(join(dir, "new.txt"), "new\n");
  const home = { AVCS_CONFIG_HOME: fresh() };
  const file = join(home.AVCS_CONFIG_HOME, "private", "ai:i.json");
  await mkdir(join(file, ".."), { recursive: true });
  const { store } = await Repo.open(dir);
  const before = await store.listOids();
  for (const text of ["{", "", JSON.stringify({ actorId: "ai:i", privateKey: "x" })]) {
    await writeFile(file, text);
    const { out } = rust(["key", "ls"], dir, home);
    assert.match(out, /signable on this machine \(0\):\nnot used to sign \(1\):\n {2}ai:i {2}\(machine keystore — holds no key that can be read\)\n/, text);
    for (const args of [["key", "provision", "ai:i"], ["key", "show", "ai:i"], ["commit", "-m", "x"]]) {
      const refused = rust(args, dir, home);
      assert.deepEqual([refused.code, refused.out], [1, ""], args.join(" "));
      assert.match(refused.err, /cannot be read as one, and nothing was done\n {2}put a copy .* move the file away .*`avcs key provision ai:i`\n/, args.join(" "));
    }
    assert.equal(await readFile(file, "utf8"), text);
    assert.deepEqual(await store.listOids(), before);
  }
  // 저장소의 파일도 그렇다.
  const own = join(dir, ".avcs", "private", "ai:i.json");
  await mkdir(join(own, ".."), { recursive: true });
  await writeFile(own, JSON.stringify({ actorId: "ai:i", privateKey: "x" }));
  assert.match(rust(["key", "provision", "ai:i"], dir, home).err, /cannot be read as a key: delete it, or move it out/);
  // 안내대로 치우면 새 키를 만든다.
  await rm(own);
  await rm(file);
  assert.equal(rust(["key", "provision", "ai:i"], dir, home).code, 0);
  assert.match(rust(["key", "ls"], dir, home).out, /signable on this machine \(1\)/);
});

test("key ls 는 서명할 수 있는 키와 아닌 키를 나눈다", async () => {
  const { dir } = await sample();
  const home = { AVCS_CONFIG_HOME: fresh() };
  const own = join(dir, ".avcs", "private");
  const machine = join(home.AVCS_CONFIG_HOME, "private");
  for (const at of [own, machine]) await mkdir(at, { recursive: true });
  const put = (at: string, id: string, key: { privateKey: string }): Promise<void> =>
    writeFile(join(at, `${id}.json`), JSON.stringify({ actorId: id, privateKey: key.privateKey }));
  const [one, two] = [generateKeypair(), generateKeypair()];
  await put(machine, "ai:machine", one);
  for (const at of [own, machine]) await put(at, "ai:same", one);
  await put(machine, "ai:differs", one);
  await put(own, "ai:differs", two);
  await put(own, "ai:repo", one);

  const { out } = rust(["key", "ls"], dir, home);
  const [can, not] = out.split("  keystore: ")[0]!.split("not used to sign (2):\n");
  assert.equal(can, "signable on this machine (2):\n  ai:machine  (machine keystore)\n  ai:same  (machine keystore — this repo has the same key)\n");
  assert.equal(not, "  ai:differs  (this repo has something else for this actor than the machine keystore)\n  ai:repo  (this repo only — not in the machine keystore)\n");
  // 나눈 대로 서명한다.
  for (const [id, code] of [["ai:machine", 0], ["ai:same", 0], ["ai:differs", 1], ["ai:repo", 1]] as const) {
    assert.equal(rust(["key", "provision", id], dir, home).code, code, id);
  }
});

test("이 기기의 키 저장소가 저장소의 private/ 와 같은 폴더이면 그 키를 쓴다", async () => {
  const dir = (await sample()).dir;
  const home = { AVCS_CONFIG_HOME: join(dir, ".avcs") };
  assert.equal(rust(["key", "provision", "human:h"], dir, home).code, 0);
  const shown = rust(["key", "show", "human:h"], dir, home);
  assert.equal(shown.code, 0, shown.err);
  assert.match(rust(["key", "provision", "human:h"], dir, home).out, /unchanged/);
});

test("다시 임명하면 그 키에 남는 역할을 보여 준다", async () => {
  const dir = (await sample()).dir;
  const home = { AVCS_CONFIG_HOME: fresh() };
  const root = fresh();
  const go = (...args: string[]): Ran => {
    const ran = rust(args, dir, home);
    assert.equal(ran.code, 0, ran.err);
    return ran;
  };
  go("root", "new", root);
  go("root", "add", `${root}.pub`);
  go("key", "provision", "human:h");
  const add = (role: string): Ran => go("member", "add", "human:h", "--role", role, "--root-key", root);
  assert.equal(add("reviewer").err, "");
  const higher = add("admin");
  assert.deepEqual([/is a (\w+) here/.exec(higher.out)![1], higher.err], ["admin", ""]);
  const lower = add("reader");
  assert.match(lower.out, /human:h is a admin here/);
  assert.match(lower.err, /did not become a reader[^]*avcs member revoke [0-9a-f]{16}/);
  assert.match(go("member", "ls").out, /members \(1\):\n {2}human:h {2}admin /);
});

test("member resign 은 이름과 모르는 역할을 따옴표 안에 보여 준다", async () => {
  const s = await sample();
  const home = { AVCS_CONFIG_HOME: fresh() };
  const root = fresh();
  const names = ['human:r (reader)  key 11', 'a" (reader)  key 22', 'b\\" (reader)  key 33'];
  const { publicKey } = generateKeypair();
  const record = { type: "membership", publicKey, issuedBy: "x", createdAt: "2026-01-01T00:00:00.000Z" };
  for (const actorId of names) await s.repo.store.put({ ...record, actorId, role: "admin" } as unknown as AnyObject);
  const role = "reader)  key 44";
  await s.repo.store.put({ ...record, actorId: "c", role } as unknown as AnyObject);
  assert.equal(rust(["root", "new", root], s.dir, home).code, 0);
  rust(["root", "add", `${root}.pub`], s.dir, home);
  const { out, err } = rust(["member", "resign", "--root-key", root], s.dir, home);
  const lines = out.split("\n").filter((l) => l.includes("  appoints "));
  assert.equal(lines.length, names.length + 1, err);
  for (const name of names) assert.ok(lines.some((l) => l.includes(`  appoints ${JSON.stringify(name)} (admin)  key `)), name);
  assert.ok(lines.some((l) => l.includes(`  appoints "c" (${JSON.stringify(role)})  key `)));
});

test("approve 는 바뀌는 것을 보여 주고, 본 head 에만 서명한다", async () => {
  const s = await sample();
  const home = { AVCS_CONFIG_HOME: fresh() };
  const root = fresh();
  const go = (...args: string[]): Ran => rust(args, s.dir, home);
  const ok = (...args: string[]): Ran => {
    const ran = go(...args);
    assert.equal(ran.code, 0, `${args.join(" ")}: ${ran.err}`);
    return ran;
  };
  assert.match(go("approve", ok("checkpoint").out.trim()).err, /has no members/);
  ok("root", "new", root);
  ok("root", "add", `${root}.pub`);
  const keys: Record<string, { keyId: string; privateKey: string }> = {};
  for (const [id, role] of [["ai:a", "proposer"], ["human:r", "reviewer"]] as const) {
    ok("key", "provision", id);
    ok("member", "add", id, "--role", role, "--root-key", root);
    keys[id] = { keyId: id, privateKey: (await json(home.AVCS_CONFIG_HOME, "private", `${id}.json`)).privateKey as string };
  }
  const repo = await Repo.open(s.dir);
  const intentOid = await repo.createIntent({ title: "t", owner: "human:h" });
  const sessionOid = await repo.startSession({ intentOid, actor });
  const put = async (path: string, causalDeps: string[]): Promise<string> => repo.proposeOperation({
    sessionOid, intentOid, actor: { kind: "ai_agent", id: "ai:a" }, target: { entityKind: "file", entityId: path },
    body: { kind: "put_file", path, blobOid: await repo.putBlob(path) }, declaredPurpose: `write\n${path}`, causalDeps, signWith: keys["ai:a"]!,
  });
  const one = await put("one.txt", []);
  const first = ok("checkpoint").out.trim();
  const approvals = async (): Promise<string[]> => (await repo.store.listOids("approval")).sort();

  // 보기만 하면 아무것도 쓰지 않는다.
  const shown = ok("approve", first).out;
  assert.match(shown, /head of main now: none[^]*files that change \(1\):\n {2}\+ one\.txt[^]*--replaces none/);
  assert.deepEqual(await approvals(), []);
  assert.match(go("approve", first, "--replaces", "none", "--as", "ai:a").err, /reviewer/);
  assert.deepEqual(await approvals(), []);
  ok("approve", first, "--replaces", "none", "--as", "human:r");
  assert.equal((await approvals()).length, 1);

  // 본 뒤에 head 가 바뀌면 서명하지 않는다.
  await repo.store.setRef("head:main", first);
  assert.match(go("approve", first, "--replaces", "none", "--as", "human:r").err, new RegExp(`is ${first} now`));
  await put("two.txt", [one]);
  const second = ok("checkpoint").out.trim();
  assert.match(ok("approve", second).out, new RegExp(`files that change \\(1\\):\\n {2}\\+ two\\.txt[^]*--replaces ${first}`));
  ok("approve", second, "--replaces", first, "--as", "human:r", "--reason", "good");
  const [made] = (await Promise.all((await approvals()).map((oid) => repo.store.get(oid)))).filter((a) => (a as unknown as Record<string, unknown>).checkpointOid === second) as unknown as Record<string, unknown>[];
  assert.deepEqual([made!.verdict, made!.replaces, made!.reason], ["approve", first, "good"]);

  await repo.store.setRef("head:main", second);
  // head 의 것을 잃는 체크포인트에는 서명하지 않는다.
  const back = go("approve", first, "--replaces", second, "--as", "human:r");
  assert.equal(back.code, 1);
  assert.match(back.err, /cannot become the head of main\n[^\n]*would be lost/);
  assert.equal((await approvals()).length, 2);

  // 빠지는 작업을 보여 준다.
  const two = (await repo.store.listOids("operation")).find((oid) => oid !== one && !s.ops.includes(oid))!;
  const decision = { type: "decision", conflictId: "c", chosenOps: [], rejectedOps: [two], reason: "r", decidedBy: { kind: "human", id: "human:r" }, createdAt: new Date().toISOString() };
  await repo.store.put({ ...decision, sig: { keyId: "human:r", alg: "ed25519", sig: signMessage(keys["human:r"]!.privateKey, computeOid("decision", decision)) } } as unknown as AnyObject);
  const third = ok("checkpoint").out.trim();
  const less = ok("approve", third).out;
  assert.match(less, new RegExp(`files that change \\(1\\):\n {2}- two\\.txt[^]*that leave \\(1\\):\n {2}${two} {2}two\\.txt {2}ai:a :: write\\\\ntwo\\.txt\n`));
  ok("approve", first, "--request-changes", "--as", "human:r");
  assert.equal((await approvals()).length, 3);
  assert.match(go("approve", one).err, /is not a checkpoint/);
});

/** 멤버가 있고, `ai:a` 가 서명한 작업 하나와 아무도 서명하지 않은 작업 둘이 있는 저장소. */
const governed = async () => {
  const s = await sample();
  const home = { AVCS_CONFIG_HOME: fresh() };
  const root = fresh();
  const go = (...args: string[]): Ran => rust(args, s.dir, home);
  const ok = (...args: string[]): Ran => {
    const ran = go(...args);
    assert.equal(ran.code, 0, `${args.join(" ")}: ${ran.err}`);
    return ran;
  };
  ok("root", "new", root);
  ok("root", "add", `${root}.pub`);
  for (const [id, role] of [["ai:a", "proposer"], ["human:r", "reviewer"], ["human:m", "maintainer"], ["human:d", "admin"]] as const) {
    ok("key", "provision", id);
    ok("member", "add", id, "--role", role, "--root-key", root);
  }
  const signWith = { keyId: "ai:a", privateKey: (await json(home.AVCS_CONFIG_HOME, "private", "ai:a.json")).privateKey as string };
  const repo = await Repo.open(s.dir);
  const intentOid = await repo.createIntent({ title: "t", owner: "human:h" });
  const sessionOid = await repo.startSession({ intentOid, actor });
  const put = async (path: string, text: string, causalDeps: string[], more: object, declaredPurpose = "p"): Promise<string> => repo.proposeOperation({
    sessionOid, intentOid, actor, target: { entityKind: "file", entityId: path },
    body: { kind: "put_file", path, blobOid: await repo.putBlob(text) }, declaredPurpose, causalDeps, ...more,
  });
  const good = await put("good.txt", `${SECRET}\n`, [], { signWith });
  const one = await put("one.txt", "1\n", [], { actor: { kind: "human", id: "human:x" } }, "a\u001b[2J\nb");
  const two = await put("two.txt", "2\n", [one], { actor: { kind: "human", id: "human:x" } });
  const state = async (): Promise<unknown> => [(await repo.store.listOids()).sort(), await repo.store.listRefs()];
  return { dir: s.dir, home, root, repo, go, ok, good, one, two, state };
};

test("promote 는 세지 않는 작업을 보여 주고, reviewer 가 서명하면 세게 한다", async () => {
  const { dir, repo, go, ok, good, one, two, state } = await governed();
  const listed = ok("promote").out;
  for (const oid of [one, two]) assert.ok(listed.includes(oid));
  assert.ok(!listed.includes(good));
  assert.match(listed, /says it is by human:x :: a\\u001b\[2J\\nb\n/);

  const before = await state();
  const refused = go("promote", one, "--as", "ai:a");
  assert.equal(refused.code, 1);
  assert.match(refused.err, /nothing was promoted: .*reviewer/);
  // 딛고 선 작업도 세지 않으면 함께 적어야 한다.
  const below = go("promote", two, "--as", "human:r");
  assert.equal(below.code, 1);
  assert.ok(below.err.includes(one));
  assert.equal(go("promote", await repo.putBlob("1\n"), "--as", "human:r").code, 1);
  assert.deepEqual(await state(), before);

  assert.match(ok("promote", one, two, two, good, "--as", "human:r", "--reason", "fine").out, new RegExp(`${good} counts already[^]*human:r answers for 2 operation`));
  assert.ok(![one, two].some((oid) => ok("promote").out.includes(oid)));
  // 이미 세면 서명하지 않는다.
  const after = await state();
  assert.equal(ok("promote", one).out, `${one} counts already\n`);
  assert.deepEqual(await state(), after);
  assert.match(ok("materialize").out, /one\.txt[^]*two\.txt/);
  const [made] = await repo.store.collect<AnyObject>("promotion") as unknown as Record<string, unknown>[];
  assert.deepEqual([made!.by, made!.reason, (made!.ops as string[]).length], ["human:r", "fine", 2]);
  // TS 도 이 작업들을 센다.
  assert.match(ts(["materialize"], dir).out, /one\.txt[^]*two\.txt/);
  const rest = [...ok("promote").out.matchAll(/^ {2}(operation_\w+) /gm)].map((m) => m[1]!);
  ok("promote", ...rest, "--as", "human:r");
  assert.equal(ok("promote").out, "(every operation counts)\n");
  assert.match(rust(["promote", "x"], (await sample()).dir).err, /has no members/);
});

test("protection 은 admin 이 서명한 규칙만 쓰고, 적지 않은 것은 그대로 둔다", async () => {
  const { dir, repo, go, ok, state } = await governed();
  assert.match(ok("protection").out, /main has no rules/);
  const before = await state();
  for (const args of [
    ["--approvals", "2", "--as", "human:m"],
    ["--approvals", "-1"], ["--approvals", "x"], ["--checks", "unit-test"], ["--finalize-role", "reviewer"],
    ["--force-push", "maybe"], ["--evidence-mode", "x"], ["--view", "none"],
  ]) {
    const refused = go("protection", "set", ...(args.includes("--as") ? args : [...args, "--as", "human:d"]));
    assert.deepEqual([refused.code, refused.out], [1, ""], args.join(" "));
  }
  assert.match(go("protection", "set", "--as", "human:m").err, /no rule was changed: .*admin/);
  assert.deepEqual(await state(), before);

  assert.match(ok("protection", "set", "--approvals", "2", "--as", "human:d").out, /approvals: 2[^]*up-to-date: yes[^]*force-push: no/);
  const set = ok("protection", "set", "--checks", "unit_test,custom:x", "--carry-approvals", "no", "--as", "human:d").out;
  assert.match(set, /approvals: 2\n[^]*checks: none → custom:x,unit_test[^]*carry-approvals: yes → no/);
  assert.match(ok("protection").out, /approvals: 2\n[^]*checks: custom:x,unit_test/);
  const { requiredApprovals, requiredChecks, finalizeRole, integration } = (await repo.getProtection("main"))!;
  assert.deepEqual({ requiredApprovals, requiredChecks, finalizeRole, integration }, {
    requiredApprovals: 2, requiredChecks: ["custom:x", "unit_test"], finalizeRole: "maintainer",
    integration: { evidenceMode: "carry-disjoint", carryApprovals: false },
  });
  assert.match(ok("protection", "set", "--approvals", "2", "--as", "human:d").out, /they were like this before/);
  // 규칙마다 적은 값이 저장된다.
  for (const [option, value, was] of [
    ["owner-approval", "yes", "no"], ["finalize-role", "admin", "maintainer"], ["signed-ops", "no", "yes"], ["up-to-date", "no", "yes"], ["force-push", "yes", "no"],
    ["bound-evidence", "yes", "no"], ["evidence-mode", "fresh", "carry-disjoint"], ["reserve-ttl-ms", "5", "(default)"], ["checks", "none", "custom:x,unit_test"],
  ] as const) {
    assert.ok(ok("protection", "set", `--${option}`, value, "--as", "human:d").out.includes(`  ${option}: ${was} → ${value}\n`), option);
    assert.ok(ok("protection").out.includes(`  ${option}: ${value}\n`), option);
  }
  assert.match(ts(["fsck"], dir).out, /healthy/);

  // 멤버가 없으면 승인을 요구하는 규칙은 채울 수 없다.
  const alone = (await sample()).dir;
  assert.match(rust(["protection", "set"], alone).err, /has no members/);
  assert.equal(rust(["protection", "set", "--approvals", "0", "--checks", "lint"], alone).code, 0);
});

test("redact 는 지울 것을 먼저 보여 주고, 본 것만 지운다", async () => {
  const { dir, home, repo, go, ok, good, one, state } = await governed();
  const blob = ((await repo.store.get(good)) as Operation).body.blobOid!;
  const holds = async (at: string): Promise<boolean> => Buffer.from(((await (await Repo.open(at)).store.get(blob)) as unknown as { data: string }).data, "base64").toString().includes(SECRET);
  const before = await state();
  const peer = await copyOf(dir);
  const shown = ok("redact", good, "--reason", "it's out").out;
  assert.match(shown, new RegExp(`${blob} {2}12 byte[^]*good\\.txt\\n {4}${good}[^]*nothing is evicted yet`));
  const again = /--seen (\w{16})/.exec(shown)![1]!;
  assert.ok(shown.includes(`avcs redact ${blob} --reason 'it'\\''s out' --seen ${again}`));
  for (const [args, why] of [
    [["--reason", "r", "--seen", again, "--as", "human:m"], /admin/],
    [["--seen", again, "--as", "human:d"], /--reason/],
    [["--reason", "r", "--seen", "0", "--as", "human:d"], /does not name what is here now/],
  ] as const) {
    const refused = go("redact", blob, ...args);
    assert.equal(refused.code, 1);
    assert.match(refused.err, why);
  }
  assert.deepEqual(await state(), before);
  assert.equal(await holds(dir), true);

  // 보고 나서 같은 내용을 쓰는 작업이 늘면 다시 봐야 한다.
  const op = (await repo.store.get(one)) as Operation;
  await repo.proposeOperation({ ...op, target: { entityKind: "file", entityId: "more.txt" }, body: { kind: "put_file", path: "more.txt", blobOid: blob } } as never);
  const stale = go("redact", blob, "--reason", "r", "--seen", again, "--as", "human:d");
  assert.equal(stale.code, 1);
  assert.match(stale.out, /more\.txt/);
  assert.equal(await holds(dir), true);
  const now = /--seen (\w{16})/.exec(stale.err)![1]!;
  ok("redact", blob, "--reason", "r", "--seen", now, "--as", "human:d");
  assert.equal(await holds(dir), false);
  assert.match(go("redact", blob).err, /was evicted here before/);
  // 저장만 되고 아직 지우지 못한 것이 있으면 다시 부를 때 지운다.
  const admin = (await json(home.AVCS_CONFIG_HOME, "private", "human:d.json")).privateKey as string;
  const rest = { type: "redaction", blobOid: await repo.putBlob("rest"), sha256: "0", length: 4, reason: "r", by: "human:d", createdAt: "2026-01-01T00:00:00.000Z" };
  const signed = await repo.store.put({ ...rest, sig: { keyId: "human:d", alg: "ed25519", sig: signMessage(admin, computeOid("redaction", rest)) } } as unknown as AnyObject);
  assert.match(ok("redact", blob).out, /^1 other blob\(s\) are evicted now[^]*was evicted here before\n$/);
  assert.equal(((await (await Repo.open(dir)).store.get(rest.blobOid)) as unknown as { redactionOid: string }).redactionOid, signed);
  assert.match(ts(["fsck"], dir).out, /healthy/);

  // TS 를 쓰는 다른 저장소도 이 redaction 을 받으면 지운다.
  const made = (await repo.store.collect<AnyObject>("redaction")).find((r) => (r as unknown as { blobOid: string }).blobOid === blob);
  const other = await Repo.open(peer);
  assert.equal(await holds(peer), true);
  await other.store.put(made!);
  assert.equal(await other.applyRedactions(), 1);
  assert.equal(await holds(peer), false);
  assert.match(rust(["redact", blob], (await sample()).dir).err, /has no members/);
});

test("checkout 은 지워진 내용이 남은 파일을 알리고, --force 를 주면 바꾼다", async () => {
  const { dir, home, root, repo, go, ok, good } = await governed();
  const long = Array.from({ length: 40_000 }, (_, n) => `${n} ${SECRET}\n`).join("");
  ok("checkout");
  await writeFile(join(dir, "long.txt"), long);
  ok("commit", "-m", "long", "--author", "ai:a");
  const text = (at: string, file: string): Promise<string> => readFile(join(at, file), "utf8");
  const blobOf = async (path: string): Promise<string> => (await repo.store.collect<Operation>("operation")).find((o) => o.body.path === path)!.body.blobOid!;
  const total = Number(/checked out (\d+) file/.exec(ok("checkout").out)![1]);
  ok("workspace", "project", "none", "--out", "out");
  // 이 기록을 나중에 받을 다른 저장소.
  const peer = await copyOf(dir);
  rust(["root", "add", `${root}.pub`], peer, home);

  for (const oid of [good, await blobOf("long.txt")]) {
    const seen = seenOf(ok("redact", oid, "--reason", "leak"));
    assert.match(ok("redact", oid, "--reason", "leak", "--seen", seen, "--as", "human:d").out, /working directories[^]*are as they were\.[^]*`avcs checkout --force`/);
  }
  ok("bundle", "all.bundle");
  assert.equal(rust(["unbundle", join(dir, "all.bundle")], peer, home).code, 0);
  await rm(join(dir, "all.bundle"));
  const old = await copyOf(dir);
  rust(["root", "add", `${root}.pub`], old, home);

  for (const at of [dir, peer]) {
    const run = (...args: string[]): Ran => rust(args, at, home);
    for (const _ of [1, 2]) {
      const left = run("checkout");
      assert.equal(left.code, 0, left.err);
      assert.ok(left.out.includes(`checked out ${total - 2} file(s)`), left.out);
      assert.match(left.err, /2 file\(s\) still hold content that was redacted, and were left as they are: good\.txt, long\.txt\n.*--force/);
      assert.deepEqual([await text(at, "good.txt"), await text(at, "long.txt")], [`${SECRET}\n`, long]);
    }
    // 안내대로 하면 풀린다.
    const refused = run("commit", "-m", "m", "--author", "ai:a");
    assert.equal(refused.code, 1);
    assert.match(refused.err, /good\.txt .*was evicted by[^]*`avcs checkout --force`/);
    const done = run("checkout", "--force");
    assert.equal(done.code, 0, done.err);
    assert.ok(done.out.includes(`checked out ${total} file(s)`), done.out);
    assert.doesNotMatch(done.err, /redacted/);
    assert.equal(await text(at, "good.txt"), "[REDACTED: leak]");
    assert.ok(!(await text(at, "long.txt")).includes(SECRET));
    await rm(join(at, "out"), { recursive: true, force: true });
    assert.match(run("commit", "-m", "m", "--author", "ai:a").out, /nothing to commit/);
  }

  // 옮긴 뒤의 파일은 TS 가 쓰는 것과 같다.
  assert.equal(ts(["checkout"], old, home).code, 0);
  for (const file of ["good.txt", "long.txt"]) assert.equal(await text(old, file), await text(dir, file));

  // 다른 폴더에 쓴 워크스페이스도 같다.
  const project = (...more: string[]): Ran => rust(["workspace", "project", "none", "--out", "out", ...more], old, home);
  assert.equal(await text(old, "out/good.txt"), `${SECRET}\n`);
  const left = project();
  assert.equal(left.code, 0, left.err);
  assert.match(left.err, /2 file\(s\) still hold content that was redacted/);
  assert.equal(await text(old, "out/good.txt"), `${SECRET}\n`);
  assert.equal(project("--force").code, 0);
  assert.equal(await text(old, "out/good.txt"), "[REDACTED: leak]");

  // 이 기기에서만 되돌린 내용은 파일이 마지막 사본이다.
  await writeFile(join(dir, "mine.txt"), "mine\n");
  ok("commit", "-m", "mine", "--author", "ai:a");
  ok("undo", "--last", "--purge", "--no-git");
  assert.doesNotMatch(go("checkout", "--force").err, /redacted/);
  assert.equal(await text(dir, "mine.txt"), "mine\n");
});

test("손상된 저장소에서는 promote, protection set, redact 가 아무것도 쓰지 않는다", async () => {
  const { dir, go, one, two, good, state } = await governed();
  const files = (await readdir(join(dir, ".avcs/objects"), { recursive: true })).filter((f) => f.includes(two));
  assert.equal(files.length, 1);
  const at = join(dir, ".avcs/objects", files[0]!);
  await writeFile(at, (await readFile(at, "utf8")).replace("two.txt", "TWO.txt"));
  const before = await state();
  for (const args of [["promote", one, "--as", "human:r"], ["protection", "set", "--as", "human:d"], ["redact", good, "--as", "human:d"]]) {
    const refused = go(...args);
    assert.deepEqual([refused.code, refused.out], [1, ""], args.join(" "));
    assert.match(refused.err, /damaged/);
  }
  assert.deepEqual(await state(), before);
});

/** `governed` 에 조각 `count` 개로 나눠 저장한 내용 하나를 더한 저장소. */
const withLong = async (count: number) => {
  const s = await governed();
  const files = async (type: string): Promise<string[]> => (await readdir(join(s.dir, ".avcs/objects"), { recursive: true })).filter((f) => f.includes(`${type}_`) && f.endsWith(".json")).map((f) => join(s.dir, ".avcs/objects", f));
  const get = async (oid: string): Promise<{ redacted?: boolean; chunks?: string[] }> => (await (await Repo.open(s.dir)).store.get(oid)) as never;
  // 조각들 사이에 오는 본체를 고른다. 본체에서 멈추면 앞의 조각만 지워진 채 남는다.
  for (let n = 0; ; n++) {
    const text = Array.from({ length: count }, (_, i) => `${n} ${i} `.padEnd(65535, "x") + "\n").join("");
    await writeFile(join(s.dir, "long.txt"), text);
    s.ok("commit", "-m", "long", "--author", "ai:a", "--allow-mass-delete");
    const op = (await s.repo.store.collect<Operation>("operation")).find((o) => o.body.path === "long.txt" && (o as unknown as { body: { blobOid: string } }).body.blobOid !== undefined && !seenLong.has(o.oid!));
    assert.ok(op);
    seenLong.add(op.oid!);
    const blob = op.body.blobOid!, parts = [...(await get(blob)).chunks!].sort();
    assert.equal(parts.length, count);
    if (parts[1]! < blob && blob < parts.at(-1)!) {
      const gone = async (): Promise<number> => (await Promise.all([blob, ...parts].map(get))).filter((b) => b.redacted).length;
      return { ...s, blob, parts, text, files, gone };
    }
  }
};
const seenLong = new Set<string>();
const seenOf = (ran: Ran): string => /--seen (\w{16})/.exec(ran.out + ran.err)![1]!;

test("도중에 끊긴 redact 는 다시 부르면 있는 서명으로 끝까지 지운다", async () => {
  // 본체가 있는 폴더를 막아 도중에 멈추게 한다. redaction 의 이름은 매번 달라서 드물게 그 폴더에
  // 놓이는데, 그러면 지우기 전에 멈춘다. 그때는 지운 것이 없는지 보고 새 저장소에서 다시 한다.
  const cutOff = async (tries: number) => {
    const s = await withLong(6);
    const { go, ok, blob, text, files, gone } = s;
    const looked = ok("redact", blob, "--reason", "r");
    assert.ok(looked.out.includes(`${blob}  ${text.length} byte(s)\n  stored in 7 blobs, all of which go\n`));
    assert.ok(!looked.out.includes("share a part"));
    const at = dirname((await files("blob")).find((f) => f.endsWith(`${blob}.json`))!);
    await chmod(at, 0o555);
    try {
      const cut = go("redact", blob, "--reason", "r", "--seen", seenOf(looked), "--as", "human:d");
      const before = await gone();
      assert.equal(cut.code, 1);
      if (tries > 1 && cut.err.includes(join("objects", basename(at), "redaction_"))) {
        assert.equal(before, 0);
        return undefined;
      }
      assert.ok(before > 0 && before < 7, `${before}: ${cut.err}`);
      assert.match(cut.err, new RegExp(`not all of it[^]*${before} of 7 blob\\(s\\) are gone`));
      const signed = (await files("redaction")).length;
      assert.equal(signed, 7);
      // 여전히 지울 수 없으면 그렇다고 알리고 실패한다.
      const still = go("redact", blob);
      assert.deepEqual([still.code, still.out], [1, ""]);
      assert.match(still.err, new RegExp(`${before} of 7`));
      return { ...s, before, signed };
    } finally {
      await chmod(at, 0o755);
    }
  };
  let left = 5;
  let state = await cutOff(left);
  while (!state) state = await cutOff(--left);
  const { dir, go, ok, blob, parts, files, gone, before, signed } = state;

  const done = ok("redact", blob);
  assert.match(done.out, new RegExp(`${before} of 7 blobs of ${blob} were evicted here before, and now ${7 - before} more are`));
  assert.ok(!/--seen|nothing/.test(done.out));
  assert.equal(await gone(), parts.length + 1);
  assert.equal((await files("redaction")).length, signed);
  assert.match(go("redact", blob).err, /^error: nothing was evicted: .*was evicted here before/);
  assert.match(ts(["fsck"], dir).out, /healthy/);
});

test("강제로 끝난 redact 도 다시 부르면 있는 서명으로 끝까지 지운다", async () => {
  const { dir, home, go, ok, blob, parts, files, gone } = await withLong(60);
  const seen = seenOf(ok("redact", blob, "--reason", "r"));
  const env = { ...process.env, ...home };
  const running = spawn(RUST, ["redact", blob, "--reason", "r", "--seen", seen, "--as", "human:d"], { cwd: dir, env, stdio: "ignore" });
  const ended = new Promise((done) => running.on("close", done));
  const paths = (await files("blob")).filter((f) => parts.some((p) => f.endsWith(`${p}.json`)));
  // 조각 하나가 짧아지면 지우는 중이다.
  while (running.exitCode === null && (await Promise.all(paths.map(async (p) => (await stat(p)).size))).every((size) => size > 1000)) await new Promise((r) => setTimeout(r, 1));
  running.kill("SIGKILL");
  await ended;
  const before = await gone();
  assert.ok(before > 0 && before < 61, `${before}`);
  const signed = (await files("redaction")).length;
  assert.equal(signed, 61);
  const again = go("redact", blob);
  assert.equal(again.code, 0, again.err);
  assert.equal(await gone(), 61);
  assert.equal((await files("redaction")).length, signed);
});

test("admin 이 서명하지 않은 redaction 으로는 이어서 지우지 않고, 남은 것을 알린다", async () => {
  const { home, repo, go, ok, blob, parts, gone } = await withLong(5);
  const key = async (id: string): Promise<string> => (await json(home.AVCS_CONFIG_HOME, "private", `${id}.json`)).privateKey as string;
  const put = async (blobOid: string, by: string, signer: string): Promise<void> => {
    const r = { type: "redaction", blobOid, sha256: "0", length: 1, reason: "r", by, createdAt: "2026-01-01T00:00:00.000Z" };
    const oid = computeOid("redaction", r);
    await repo.store.put({ ...r, sig: { keyId: signer, alg: "ed25519", sig: signMessage(await key(signer), oid) } } as unknown as AnyObject);
  };
  await put(parts[0]!, "human:d", "human:m");
  await put(parts[1]!, "human:m", "human:m");
  assert.match(ok("redact", blob).out, /nothing is evicted yet/);
  assert.equal(await gone(), 0);
  // 하나만 유효하면 그것만 지우고, 나머지는 새로 확인해야 한다.
  await put(parts[2]!, "human:d", "human:d");
  const some = go("redact", blob);
  assert.equal(some.code, 1);
  assert.match(some.out, /0 of 6 blobs of [^]* and now 1 more are/);
  assert.match(some.out, /left in 5 blobs, all of which go\. 1 are gone already/);
  assert.match(some.err, /5 of 6 blobs [^]*still here/);
  assert.equal(await gone(), 1);
  await put(parts[3]!, "human:d", "human:d");
  assert.match(go("redact", blob, "--reason", "r", "--seen", "0", "--as", "human:d").err, /^error: nothing else was evicted: --seen does not name/);
  assert.equal(await gone(), 2);
  // 본체가 지워지면 조각을 알 수 없으니, 세지 않는 redaction 이 적은 것을 알린다.
  await put(blob, "human:d", "human:d");
  const last = go("redact", blob);
  assert.equal(last.code, 1);
  assert.match(last.err, /3 of 6 blobs /);
  for (const part of parts) assert.equal(last.err.includes(part), part !== parts[2] && part !== parts[3]);
  const left = go("redact", blob);
  assert.equal(left.code, 1);
  for (const part of parts) assert.equal(left.err.includes(part), parts.indexOf(part) < 2);
  assert.equal(await gone(), 3);
  ok("redact", parts[0]!, "--reason", "r", "--seen", seenOf(ok("redact", parts[0]!)), "--as", "human:d");
  assert.equal(await gone(), 4);
});

test("protection 은 admin 이 서명하지 않은 규칙을 이어받지 않고, 그렇다고 알린다", async () => {
  const { dir, repo, go, ok, state } = await governed();
  await repo.setProtection({ view: "main", requiredApprovals: 2, requireOwnerApproval: true, requiredChecks: [], finalizeRole: "maintainer", requireSignedOps: true, requireUpToDate: true, allowForcePush: false });
  const shown = ok("protection");
  assert.match(shown.out, /owner-approval: yes/);
  assert.match(shown.err, /not confirmed that an admin has signed these rules of main/);
  const before = await state();
  const every = ["--approvals", "2", "--owner-approval", "yes", "--checks", "none", "--finalize-role", "maintainer", "--signed-ops", "yes", "--up-to-date", "yes",
    "--force-push", "no", "--bound-evidence", "no", "--evidence-mode", "fresh", "--carry-approvals", "yes", "--reserve-ttl-ms", "default"];
  // 하나라도 적지 않으면 바꾸지 않는다.
  for (let i = 0; i < every.length; i += 2) {
    const refused = go("protection", "set", ...every.slice(0, i), ...every.slice(i + 2), "--as", "human:d");
    assert.deepEqual([refused.code, refused.out], [1, ""]);
    assert.match(refused.err, /no rule was changed: no admin has signed[^]*approvals: 2\n[^]*owner-approval: yes\n/);
    assert.ok(refused.err.endsWith(`name also ${every[i]}\n`), refused.err);
  }
  assert.match(go("protection", "set", ...every, "--as", "human:m").err, /admin/);
  assert.deepEqual(await state(), before);
  ok("protection", "set", ...every, "--as", "human:d");
  assert.equal(ok("protection").err, "");
  assert.equal((await repo.getProtection("main"))!.integration!.reserveTtlMs, undefined);
  assert.match(ok("protection", "set", "--approvals", "1", "--as", "human:d").out, /approvals: 2 → 1[^]*owner-approval: yes/);
  assert.match(ts(["fsck"], dir).out, /healthy/);
  // root 키가 없는 기기는 누가 admin 인지 모른다.
  const unknown = rust(["protection"], dir, { AVCS_CONFIG_HOME: fresh() });
  assert.match(unknown.err, /not confirmed[^]*trusts no root key/);
});

test("redact 는 조각을 함께 쓰는 내용, 같은 파일의 남는 내용, 다른 오브젝트를 모두 보여 준다", async () => {
  const { dir, repo, go, ok, blob, text } = await withLong(6);
  const operation = (await repo.store.collect<Operation>("operation")).find((o) => o.body.blobOid === blob)!;
  // 앞의 다섯 조각이 같은 내용과, 같은 파일의 다음 내용.
  await writeFile(join(dir, "other.txt"), `${text.slice(0, 5 * 65536)}other`);
  await writeFile(join(dir, "long.txt"), "short\n");
  ok("commit", "-m", "more", "--author", "ai:a", "--allow-mass-delete");
  await repo.store.put({ type: "evidence", targetOid: operation.oid, kind: "lint", result: "pass", logOid: blob, producedBy: actor, createdAt: "2026-01-01T00:00:00.000Z" } as unknown as AnyObject);
  const ops = await repo.store.collect<Operation>("operation");
  const other = ops.find((o) => o.body.path === "other.txt")!.body.blobOid!, short = ops.filter((o) => o.body.path === "long.txt").map((o) => o.body.blobOid!).find((o) => o !== blob && ops.some((p) => p.body.blobOid === o && p.causalDeps.length > 0))!;
  const shown = ok("redact", blob).out;
  assert.match(shown, new RegExp(`other object\\(s\\) name it[^]*share a part with it and cannot be read any more afterwards \\(1\\):\\n  ${other}\\n[^]*which stay[^]*long\\.txt\\n[^]*${short}`));
  // 함께 쓰던 내용은 하나를 지운 뒤 읽을 수 없고, 따로 지울 수 있다.
  ok("redact", blob, "--reason", "r", "--seen", seenOf(go("redact", blob)), "--as", "human:d");
  const rest = go("redact", other);
  assert.equal(rest.code, 1);
  assert.match(rest.out, /5 are gone already/);
  assert.match(ok("redact", short).out, /6 byte/);
});
