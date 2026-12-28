// TS ↔ Rust CLI 비교 — git 과 잇는 명령, 그리고 blame·release·bundle.
//
// git 은 여기서 만든 임시 저장소에서만 부른다. 훅은 만든 구현이 다시 불리므로 사본마다 따로 돌린다.
import { after, test } from "node:test";
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { existsSync } from "node:fs";
import { chmod, cp, mkdir, mkdtemp, readFile, realpath, rm, stat, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { Repo } from "../../reference/src/api/repo.ts";
import type { Actor, Release } from "../../reference/src/objects/types.ts";

const RUST = process.env.AVCS_BIN ?? fileURLToPath(new URL("../../target/debug/avcs", import.meta.url));
const TS = fileURLToPath(new URL("../../reference/src/cli.ts", import.meta.url));

const scratch = await realpath(await mkdtemp(join(tmpdir(), "avcs-cross-git-")));
after(() => rm(scratch, { recursive: true, force: true }));
let made = 0;
const fresh = (): string => join(scratch, String(made++));

type Ran = { out: string; err: string; code: number | null };
type Cli = (args: string[], cwd: string, more?: Record<string, string>) => Ran;
const run = (bin: string, args: string[], cwd: string, more: Record<string, string> = {}): Ran => {
  const env = {
    ...process.env, AVCS_CONFIG_HOME: join(scratch, "home"), NODE_NO_WARNINGS: "1", AVCS_HOOK_TIMEOUT_MS: "0",
    GIT_CONFIG_GLOBAL: "/dev/null", GIT_CONFIG_NOSYSTEM: "1",
    GIT_AUTHOR_NAME: "t", GIT_AUTHOR_EMAIL: "t@example.com", GIT_COMMITTER_NAME: "t", GIT_COMMITTER_EMAIL: "t@example.com",
    ...more,
  };
  const r = spawnSync(bin, args, { cwd, env, encoding: "utf8" });
  return { out: r.stdout, err: r.stderr, code: r.status };
};
const ts: Cli = (args, cwd, more) => run(process.execPath, ["--experimental-strip-types", TS, ...args], cwd, more);
const rust: Cli = (args, cwd, more) => run(RUST, args, cwd, more);
const both: [string, Cli][] = [["rust", rust], ["ts", ts]];
const git = (cwd: string, ...args: string[]): string => {
  const r = run("git", args, cwd);
  assert.equal(r.code, 0, `git ${args.join(" ")}: ${r.err}`);
  return r.out.trim();
};
/** 부를 때마다 다른 oid 와 커밋 이름을 가린다. */
const plain = (text: string): string =>
  text.replace(/checkpoint_[0-9a-f]+/g, "CHECKPOINT").replace(/intent_[0-9a-f]+/g, "INTENT").replace(/release_[0-9a-f]+/g, "RELEASE")
    .replace(/op(eration)?_[0-9a-f]+/g, "OP").replace(/\b[0-9a-f]{12}\b(?=…? (↔|is a|does|\())/g, "SHA").replace(/\[(\S+) (\(root-commit\) )?[0-9a-f]{7,}\]/g, "[$1 $2SHA]")
    .replace(/[0-9-]{10}T[0-9:.]{12}Z/g, "TIME");
const shown = (r: Ran): Ran => ({ out: plain(r.out), err: plain(r.err), code: r.code });
const same = (args: string[], a: string, b: string = a): Ran => {
  const answer = shown(rust(args, a));
  assert.deepEqual(answer, shown(ts(args, b)), args.join(" "));
  return answer;
};
const put = async (dir: string, files: Record<string, string>): Promise<void> => {
  for (const [path, text] of Object.entries(files)) {
    await mkdir(dirname(join(dir, path)), { recursive: true });
    await writeFile(join(dir, path), text);
  }
};
const actor: Actor = { kind: "human", id: "human:h" };
/** 같은 내용의 git 저장소 둘. 하나는 Rust 가, 하나는 TS 가 쓴다. */
async function pair(files: Record<string, string>, mode: "sidecar" | "committed" = "sidecar"): Promise<[string, string]> {
  const dir = fresh();
  await mkdir(dir);
  git(dir, "init", "-q", "-b", "main");
  const repo = await Repo.init(dir);
  await repo.setGitMode(mode);
  await put(dir, files);
  const other = fresh();
  await cp(dir, other, { recursive: true });
  return [dir, other];
}
const treeOf = async (dir: string, view = "main", workspace?: string): Promise<string> =>
  (await (await Repo.open(dir)).materialize(view, workspace ? { workspace } : undefined)).treeHash;

test("git-mode 는 같은 설정과 무시 목록을 쓴다", async () => {
  const [a, b] = await pair({});
  assert.match(same(["git-mode"], a, b).out, /sidecar/);
  for (const mode of ["committed", "sidecar", "committed"]) {
    same(["git-mode", mode], a, b);
    for (const file of ["config.json", ".gitignore", ".gitattributes"]) {
      const of = (dir: string): Promise<string | null> => readFile(join(dir, ".avcs", file), "utf8").catch(() => null);
      assert.equal(await of(a), await of(b), `${mode} ${file}`);
    }
  }
  assert.equal(same(["git-mode", "other"], a, b).code, 1);
});

test("git-sync 는 같은 것을 담고, 커밋을 체크포인트와 잇는다", async () => {
  const [a, b] = await pair({ "a.txt": "1\n", "src/b.ts": "2\n", ".gitignore": "ignored/\n", "ignored/x": "x\n" });
  assert.equal(same(["git-sync"], a, b).code, 1);
  assert.match(same(["git-sync", "-m", "one", "--no-add"], a, b).out, /captured 3 op/);
  assert.equal(git(a, "diff", "--cached", "--name-only"), "");
  same(["git-sync", "-m", "none"], a, b);
  for (const dir of [a, b]) await put(dir, { "a.txt": "1\n2\n", "c.txt": "3\n" });
  const done = same(["git-sync", "-m", "two", "--commit"], a, b);
  assert.equal(done.code, 0, done.err);
  assert.equal(await treeOf(a), await treeOf(b));
  for (const dir of [a, b]) {
    assert.match(git(dir, "log", "-1", "--format=%B"), /^two\n\nAVCS-Checkpoint: checkpoint_\w+\nAVCS-TreeHash: \w+\nAVCS-Intent: intent_\w+$/);
    // 누가 이었든 둘 다 확인할 수 있다.
    assert.match(same(["verify-git"], dir).out, /faithful projection/);
    const repo = await Repo.open(dir);
    assert.ok(await repo.gitCheckpoint(git(dir, "rev-parse", "HEAD")));
  }
  // 이어 둔 것이 없으면 커밋 메시지에서 찾는다.
  for (const dir of [a, b]) git(dir, "commit", "-q", "--allow-empty", "-m", git(dir, "log", "-1", "--format=%B"));
  assert.equal(same(["verify-git", "HEAD"], a, b).code, 0);
  for (const dir of [a, b]) {
    await put(dir, { "a.txt": "other\n", "d.txt": "4\n" });
    await rm(join(dir, "c.txt"));
    git(dir, "add", "-A");
    git(dir, "commit", "-q", "-m", git(dir, "log", "-1", "--format=%B"));
  }
  const differs = same(["verify-git"], a, b);
  assert.match(differs.err, /git only: d.txt[^]*avcs only: c.txt[^]*content: a.txt/);
  for (const dir of [a, b]) git(dir, "commit", "-q", "--allow-empty", "-m", "bare");
  assert.match(same(["verify-git"], a, b).err, /no AVCS checkpoint/);
  // TS 는 git 이 쓴 오류도 함께 낸다.
  const [r, t] = [rust(["verify-git", "nothing"], a), ts(["verify-git", "nothing"], b)];
  assert.deepEqual([r.code, r.out], [t.code, t.out]);
  assert.equal(r.code, 1);
  assert.ok(t.err.endsWith(r.err) && r.err.startsWith("not a git repo"), r.err);
});

test("git-sync 는 충돌이 열려 있으면 git 에 담지 않는다", async () => {
  const [a, b] = await pair({ "a.txt": "x\n" });
  const repo = await Repo.open(a);
  const intentOid = await repo.createIntent({ title: "t", owner: "human:h" });
  for (const id of ["ai:a", "ai:b"]) {
    const by: Actor = { kind: "ai_agent", id };
    const sessionOid = await repo.startSession({ intentOid, actor: by });
    await repo.proposeOperation({
      sessionOid, intentOid, actor: by, target: { entityKind: "file", entityId: "n.txt" },
      body: { kind: "put_file", path: "n.txt", blobOid: await repo.putBlob(`${id}\n`) }, declaredPurpose: id, causalDeps: [],
    });
  }
  await rm(b, { recursive: true });
  await cp(a, b, { recursive: true });
  for (const dir of [a, b]) await writeFile(join(dir, "n.txt"), (await (await Repo.open(dir)).materializedBytes(await repo.materialize())).find((f) => f.path === "n.txt")?.bytes ?? "");
  const [r, t] = [rust(["git-sync", "-m", "m"], a), ts(["git-sync", "-m", "m"], b)];
  assert.equal(r.code, t.code);
  if (t.code === 1) {
    assert.match(r.err, /open conflict\(s\) need a human/);
    assert.equal(git(a, "diff", "--cached", "--name-only"), "");
  }
});

/** 훅을 깔고 git 만 쓴다. 두 구현의 저장소가 같은 상태가 되는지 본다. */
test("훅은 git commit 과 merge 를 따라간다", { skip: process.platform === "win32" }, async () => {
  const [a, b] = await pair({ "a.txt": "1\n" });
  const dirs: [string, Cli][] = [[a, rust], [b, ts]];
  same(["install-hooks"], a, b);
  for (const phase of ["pre-commit", "prepare-commit-msg", "post-commit", "post-merge", "post-checkout"]) {
    assert.ok((await stat(join(a, ".git/hooks", phase))).mode & 0o100, phase);
  }
  const commit = async (files: Record<string, string>, message: string): Promise<void> => {
    for (const [dir] of dirs) {
      await put(dir, files);
      git(dir, "add", "-A");
      const done = run("git", ["commit", "-m", message], dir);
      assert.equal(done.code, 0, done.err);
    }
  };
  await commit({ "a.txt": "1\n" }, "first");
  assert.equal(await treeOf(a), await treeOf(b));
  for (const [dir] of dirs) {
    assert.match(git(dir, "log", "-1", "--format=%B"), /^first\n\nAVCS-Checkpoint: /);
    assert.ok(await (await Repo.open(dir)).gitCheckpoint(git(dir, "rev-parse", "HEAD")), "이어 둔다");
    assert.equal(same(["verify-git"], dir).code, 0);
  }

  // 스테이지하지 않은 편집은 커밋에 들지 않는다.
  for (const [dir] of dirs) {
    await put(dir, { "a.txt": "1\n2\n", "later.txt": "l\n" });
    git(dir, "add", "a.txt");
    git(dir, "commit", "-q", "-m", "part");
    assert.equal(git(dir, "show", "--name-only", "--format=", "HEAD"), "a.txt");
    assert.equal(git(dir, "status", "--porcelain"), "?? later.txt");
    await rm(join(dir, "later.txt"));
  }
  for (const [dir] of dirs) git(dir, "commit", "-q", "--allow-empty", "-m", "gone");

  for (const [dir] of dirs) git(dir, "checkout", "-q", "-b", "topic");
  await commit({ "t.txt": "t\n" }, "on topic");
  assert.equal(await treeOf(a, "main", "topic"), await treeOf(b, "main", "topic"));
  for (const [dir] of dirs) {
    git(dir, "checkout", "-q", "main");
    const merged = run("git", ["merge", "--no-ff", "-m", "merge", "topic"], dir);
    assert.equal(merged.code, 0, merged.err);
    assert.match(merged.out + merged.err, /avcs: landed workspace topic/);
    assert.ok((await (await Repo.open(dir)).landedWorkspaces()).includes("topic"));
  }
  assert.equal(await treeOf(a), await treeOf(b));
  assert.match(same(["log"], a).out, /t\.txt/);
});

test("충돌이 있으면 pre-commit 이 커밋을 막고, 저장소가 없으면 막지 않는다", async () => {
  const [a, b] = await pair({});
  for (const args of [["git-hook"], ["git-hook", "nothing"], ["git-hook", "prepare-commit-msg"]]) {
    const [r, t] = [rust(args, a), ts(args, b)];
    assert.equal(r.code, t.code, args.join(" "));
  }
  const bare = fresh();
  await mkdir(bare);
  git(bare, "init", "-q");
  for (const [name, cli] of both) {
    const r = cli(["git-hook", "pre-commit"], bare);
    assert.equal(r.code, 0, name);
    assert.match(r.err, /no AVCS repo at or above/, name);
  }
});

test("post-checkout 은 새 작업 폴더를 주 저장소에 잇는다", async () => {
  const [a, b] = await pair({ "a.txt": "1\n" });
  for (const dir of [a, b]) {
    git(dir, "add", "-A");
    git(dir, "commit", "-q", "-m", "x");
    git(dir, "worktree", "add", "-q", `${dir}-w`, "-b", "topic");
  }
  for (const [dir, cli] of [[a, rust], [b, ts]] as const) {
    const r = cli(["git-hook", "post-checkout"], `${dir}-w`);
    assert.equal(r.out, `avcs: attached this working tree → ${join(dir, ".avcs")}\n`);
    assert.equal(await readFile(join(`${dir}-w`, ".avcs"), "utf8"), `avcsdir: ${join(dir, ".avcs")}\n`);
    assert.equal(cli(["git-hook", "post-checkout"], `${dir}-w`).out, "");
  }
});

test("시간이 다 되면 담은 데까지 남기고 git 을 보내 준다", async () => {
  const files = Object.fromEntries(Array.from({ length: 5 }, (_, i) => [`f${i}.txt`, `${i}\n`]));
  const [a] = await pair(files);
  git(a, "add", "-A");
  const r = rust(["git-hook", "pre-commit"], a, { AVCS_HOOK_TIMEOUT_MS: "0.001" });
  assert.equal(r.code, 0, r.err);
  assert.match(r.err, /exceeded 0\.001ms/);
  assert.equal(rust(["git-hook", "pre-commit"], a).code, 0);
  assert.equal(Object.keys(files).length, (await (await Repo.open(a)).materialize()).tree.size);
});

test("작업 폴더 여럿이 동시에 커밋해도 막히지 않고, 모두 담긴다", { skip: process.platform === "win32" }, async () => {
  const [dir] = await pair({ "a.txt": "1\n" });
  rust(["install-hooks"], dir);
  git(dir, "add", "-A");
  git(dir, "commit", "-q", "-m", "one");
  const names = ["w1", "w2", "w3"];
  for (const name of names) {
    git(dir, "worktree", "add", "-q", "-b", name, `${dir}-${name}`);
    await put(`${dir}-${name}`, Object.fromEntries(Array.from({ length: 40 }, (_, i) => [`${name}/${i}.txt`, `${name} ${i}\n`])));
    git(`${dir}-${name}`, "add", "-A");
  }
  const env = { ...process.env, AVCS_CONFIG_HOME: join(scratch, "home"), AVCS_HOOK_TIMEOUT_MS: "0", GIT_CONFIG_GLOBAL: "/dev/null", GIT_CONFIG_NOSYSTEM: "1", GIT_AUTHOR_NAME: "t", GIT_AUTHOR_EMAIL: "t@example.com", GIT_COMMITTER_NAME: "t", GIT_COMMITTER_EMAIL: "t@example.com" };
  await Promise.all(names.map((name) => new Promise<void>((resolve, reject) => {
    const child = spawn("git", ["commit", "-q", "-m", name], { cwd: `${dir}-${name}`, env });
    let err = "";
    child.stderr.on("data", (part) => (err += part));
    child.on("close", (code) => (code === 0 ? resolve() : reject(new Error(`${name}: ${err}`))));
  })));
  for (const name of names) {
    assert.match(git(`${dir}-${name}`, "log", "-1", "--format=%B"), /AVCS-Checkpoint: /);
    const { tree } = await (await Repo.open(dir)).materialize("main", { workspace: name });
    assert.equal([...tree.keys()].filter((path) => path.startsWith(`${name}/`)).length, 40);
  }
});

test("다른 프로세스가 파일을 잠그고 있으면 git 을 보내 주고, 다음 커밋이 담는다", async () => {
  const [a] = await pair({ "a.txt": "1\n" });
  git(a, "add", "-A");
  const lock = join(a, ".avcs/locks/checkout.lock");
  const owner = `1:${Date.now() + 3_600_000}:0`;
  await put(lock, { owner });
  const r = rust(["git-hook", "pre-commit"], a);
  assert.equal(r.code, 0, r.err);
  assert.match(r.err, /keeps the working files locked/);
  assert.equal(await readFile(join(lock, "owner"), "utf8"), owner, "남의 잠금은 그대로다");
  await rm(lock, { recursive: true });
  assert.equal(rust(["git-hook", "pre-commit"], a).code, 0);
  assert.deepEqual([...(await (await Repo.open(a)).materialize()).tree.keys()], ["a.txt"]);
});

test("시간이 다 되어 끝난 훅은 제 잠금을 남기지 않는다", async () => {
  const [a] = await pair(Object.fromEntries(Array.from({ length: 300 }, (_, i) => [`f${i}.txt`, `${i}\n`])));
  git(a, "add", "-A");
  for (const ms of ["1", "2", "4", "8", "16", "32", "64"]) {
    const r = rust(["git-hook", "pre-commit"], a, { AVCS_HOOK_TIMEOUT_MS: ms });
    assert.equal(r.code, 0, r.err);
    assert.equal(existsSync(join(a, ".avcs/locks/checkout.lock")), false, `${ms}ms`);
  }
  const next = rust(["git-hook", "pre-commit"], a);
  assert.equal(next.code, 0, next.err);
  assert.doesNotMatch(next.err, /locked/);
  assert.equal((await (await Repo.open(a)).materialize()).tree.size, 300);
});

test("남의 훅은 --force 없이 바꾸지 않는다", async () => {
  const [a, b] = await pair({});
  for (const dir of [a, b]) {
    await mkdir(join(dir, ".git/hooks"), { recursive: true });
    await writeFile(join(dir, ".git/hooks/pre-commit"), "#!/bin/sh\nexit 0\n");
    await chmod(join(dir, ".git/hooks/pre-commit"), 0o755);
  }
  assert.match(same(["install-hooks"], a, b).out, /skipped .*: pre-commit/);
  assert.equal(await readFile(join(a, ".git/hooks/pre-commit"), "utf8"), "#!/bin/sh\nexit 0\n");
  assert.doesNotMatch(same(["install-hooks", "--force"], a, b).out, /skipped/);
  const outside = fresh();
  await mkdir(outside);
  await Repo.init(outside);
  assert.match(same(["install-hooks"], outside).err, /not a git repo/);
});

test("init 은 git 저장소의 맨 위에만 훅을 깐다", async () => {
  const [a, b] = [fresh(), fresh()];
  for (const dir of [a, b]) {
    await mkdir(join(dir, "sub"), { recursive: true });
    git(dir, "init", "-q");
  }
  const lines = (r: Ran, dir: string): string => r.out.replaceAll(dir, "DIR");
  assert.equal(lines(rust(["init"], join(a, "sub")), a), lines(ts(["init"], join(b, "sub")), b));
  assert.equal(existsSync(join(a, ".git/hooks/pre-commit")), false);
  assert.equal(lines(rust(["init"], a), a), lines(ts(["init"], b), b));
  assert.ok(existsSync(join(a, ".git/hooks/pre-commit")));
});

test("blame 은 두 구현의 답이 같다", async () => {
  const [dir] = await pair({ "a.txt": "1\n", "b/한글.txt": "2\n" });
  ts(["commit", "-m", "처음"], dir);
  await writeFile(join(dir, "a.txt"), "1\n2\n");
  rust(["commit", "-m", "둘째", "--author", "human:o"], dir);
  assert.match(same(["blame", "a.txt"], dir).out, /^human:o[^]*why: 둘째 {2}\[intent: 둘째\]/);
  same(["blame", "file:b/한글.txt"], dir);
  same(["blame", "file:nothing"], dir);
  assert.equal(same(["blame", "nothing"], dir).code, 1);
  assert.equal(same(["blame"], dir).code, 1);
  await (await Repo.open(dir)).createLine("rel");
  same(["blame", "a.txt", "--line", "rel"], dir);
});

test("release 는 같은 목록을 쓴다", async () => {
  const pkg = JSON.stringify({ dependencies: { b: "1", "a-b": "2", a: "3" }, devDependencies: { b: "4", é: "5" } });
  const [a, b] = await pair({ "z.txt": "z\n", "package.json": pkg, "sub/package.json": "{", "b.bin": "\0\u00ff" });
  for (const [dir, cli] of [[a, rust], [b, ts]] as const) assert.equal(cli(["commit", "-m", "m"], dir).code, 0);
  assert.equal(same(["release", "-m", "s"], a, b).code, 1);
  assert.equal(same(["release", "main", "-m", "s"], a, b).code, 0);
  const of = async (dir: string): Promise<Partial<Release>> => {
    const repo = await Repo.open(dir);
    const release = await repo.store.get<Release>((await repo.store.getRef("release:main:latest"))!);
    const { oid, checkpointOid, createdAt, ...rest } = release;
    assert.ok(oid && checkpointOid && createdAt);
    return rest;
  };
  assert.deepEqual(await of(a), await of(b));
  assert.equal((await of(a)).sbom!.components.length, 8);
});

test("bundle 은 서로 읽히고, 비공개 작업은 싣지 않는다", async () => {
  const [dir] = await pair({ "a.txt": "1\n", "b.txt": "2\n" });
  ts(["commit", "-m", "m"], dir);
  same(["bundle"], dir);
  assert.equal(rust(["bundle", "r.json"], dir).out, ts(["bundle", "r.json"], dir).out);
  rust(["bundle", "r.json"], dir);
  ts(["bundle", "t.json"], dir);
  const read = async (file: string): Promise<{ version: number; objects: { oid: string }[]; refs: object }> => {
    const b = JSON.parse(await readFile(join(dir, file), "utf8"));
    b.objects.sort((x: { oid: string }, y: { oid: string }) => (x.oid < y.oid ? -1 : 1));
    return b;
  };
  assert.deepEqual(await read("r.json"), await read("t.json"));
  for (const file of ["r.json", "t.json"]) {
    const [a, b] = [fresh(), fresh()];
    for (const to of [a, b]) {
      await mkdir(to);
      await Repo.init(to);
    }
    same(["unbundle", join(dir, file)], a, b);
    assert.equal(await treeOf(a), await treeOf(dir));
    assert.match(same(["blame", "a.txt"], a, b).out, /why: m/);
  }
  const repo = await Repo.open(dir);
  const intentOid = await repo.createIntent({ title: "stash", owner: "human:h" });
  const sessionOid = await repo.startSession({ intentOid, actor });
  const [own, shared] = [await repo.putBlob("only here\n"), await repo.putBlob("1\n")];
  const ops = [];
  for (const [path, blobOid] of [["s.txt", own], ["t.txt", shared]] as const) {
    ops.push(await repo.proposeOperation({
      sessionOid, intentOid, actor, private: true, target: { entityKind: "file", entityId: path },
      body: { kind: "put_file", path, blobOid }, declaredPurpose: "stash", causalDeps: [],
    }));
  }
  const told = rust(["bundle", "p.json"], dir);
  assert.match(told.err, /3 private object\(s\) are not in the bundle/);
  const oids = (await read("p.json")).objects.map((o) => o.oid);
  for (const oid of [...ops, own]) assert.ok(!oids.includes(oid), oid);
  assert.ok(oids.includes(shared));
});
