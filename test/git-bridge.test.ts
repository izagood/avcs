// PR-A — AVCS ↔ Git bridge: git modes, reindex, and the git-sync round trip (docs/14).
import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdtemp, rm, writeFile, mkdir, readFile, cp } from "node:fs/promises";
import { existsSync } from "node:fs";
import { execFileSync, spawnSync } from "node:child_process";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { Repo } from "../src/api/repo.ts";
import type { Actor } from "../src/objects/types.ts";

const dev: Actor = { kind: "human", id: "human:dev" };
const mkrepo = () => mkdtemp(join(tmpdir(), "avcs-git-"));

const CLI = fileURLToPath(new URL("../src/cli.ts", import.meta.url));
const hasGit = (() => { try { execFileSync("git", ["--version"], { stdio: "ignore" }); return true; } catch { return false; } })();
const git = (cwd: string, ...a: string[]) => execFileSync("git", a, { cwd, stdio: ["ignore", "pipe", "ignore"] }).toString().trim();
const avcs = (cwd: string, ...a: string[]) =>
  execFileSync(process.execPath, ["--experimental-strip-types", CLI, ...a], { cwd, stdio: ["ignore", "pipe", "pipe"] }).toString();

test("init defaults to sidecar mode and ignores all of .avcs/", async () => {
  const dir = await mkrepo();
  const repo = await Repo.init(dir);
  await repo.setGitMode("sidecar"); // what `avcs init` does
  assert.equal(await repo.getGitMode(), "sidecar");
  const gi = await readFile(join(dir, ".avcs", ".gitignore"), "utf8");
  assert.match(gi, /^\*$/m, "sidecar ignores everything under .avcs/");
});

test("setGitMode('committed') tracks objects/refs but ignores rebuildable caches", async () => {
  const dir = await mkrepo();
  const repo = await Repo.init(dir);
  await repo.setGitMode("committed");
  assert.equal(await repo.getGitMode(), "committed");
  const gi = await readFile(join(dir, ".avcs", ".gitignore"), "utf8");
  // caches & local state are ignored…
  for (const ig of ["/indexes/", "/snapshot/", "/locks/", "/oplog", "/objlog"]) {
    assert.ok(gi.includes(ig), `committed mode ignores ${ig}`);
  }
  // …but objects/refs are NOT (no `*` blanket).
  assert.ok(!/^\*$/m.test(gi), "committed mode does not blanket-ignore .avcs/");
});

test("git mode survives a re-open (persisted in .avcs/config.json) and defaults safe", async () => {
  const dir = await mkrepo();
  const repo = await Repo.init(dir);
  await repo.setGitMode("committed");
  const reopened = await Repo.open(dir);
  assert.equal(await reopened.getGitMode(), "committed");

  // A repo created before this feature (no config.json) defaults to sidecar.
  const legacy = await mkrepo();
  const lrepo = await Repo.init(legacy);
  await rm(join(legacy, ".avcs", "config.json"), { force: true });
  assert.equal(await (await Repo.open(legacy)).getGitMode(), "sidecar");
});

test("git-sync captures edits, checkpoints, reprojects, and ensures a .gitignore", async () => {
  const dir = await mkrepo();
  const repo = await Repo.init(dir);
  await repo.setGitMode("sidecar");

  await mkdir(join(dir, "src"), { recursive: true });
  await writeFile(join(dir, "src/app.ts"), "export const v = 1\n", "utf8");
  await writeFile(join(dir, "README.md"), "# hi\n", "utf8");

  const r = await repo.gitSync({ message: "init", actor: dev });
  assert.equal(r.mode, "sidecar");
  assert.deepEqual(r.captured.added, ["README.md", "src/app.ts"]);
  assert.equal(r.captured.ops.length, 2);
  assert.equal(r.conflicts.length, 0);
  assert.ok(r.checkpoint, "a checkpoint was created");
  assert.ok(r.treeHash, "a treeHash was returned");

  // The working tree is now exactly the materialized projection.
  const files = (await repo.materializedFiles(await repo.materialize())).map((f) => f.path).sort();
  assert.deepEqual(files, ["README.md", "src/app.ts"]);
  assert.ok(existsSync(join(dir, ".avcs", ".gitignore")), "gitignore ensured");

  // A no-op second sync captures nothing and stays clean.
  const r2 = await repo.gitSync({ message: "noop", actor: dev });
  assert.equal(r2.captured.ops.length, 0);
  assert.equal(r2.conflicts.length, 0);
});

test("provenance: trailer + back-link round-trip, and checkpointFiles verifies the projection", async () => {
  const dir = await mkrepo();
  const repo = await Repo.init(dir);
  await repo.setGitMode("sidecar");
  await mkdir(join(dir, "src"), { recursive: true });
  await writeFile(join(dir, "src/app.ts"), "export const v = 1\n", "utf8");
  const r = await repo.gitSync({ message: "init", actor: dev });

  // trailer is a well-formed block linking checkpoint + treeHash.
  const trailer = repo.gitTrailer({ checkpoint: r.checkpoint!, treeHash: r.treeHash!, intent: r.captured.intent });
  assert.match(trailer, new RegExp(`AVCS-Checkpoint: ${r.checkpoint}`));
  assert.match(trailer, new RegExp(`AVCS-TreeHash: ${r.treeHash}`));

  // avcs→git back-link round-trips through a ref.
  const fakeSha = "0123456789abcdef0123456789abcdef01234567";
  await repo.recordGitCommit(fakeSha, r.checkpoint!);
  assert.equal(await repo.gitCheckpoint(fakeSha), r.checkpoint);
  assert.equal(await repo.gitCheckpoint("deadbeef"), null);

  // checkpointFiles reproduces the exact projection the checkpoint froze.
  const cf = await repo.checkpointFiles(r.checkpoint!);
  assert.equal(cf.treeHashOk, true, "recorded treeHash still reproduces from the frontier");
  assert.deepEqual(cf.files.map((f) => f.path).sort(), ["src/app.ts"]);
  assert.equal(cf.files.find((f) => f.path === "src/app.ts")?.content, "export const v = 1\n");
});

test("trailer can be disabled via config; defaults on", async () => {
  const dir = await mkrepo();
  const repo = await Repo.init(dir);
  assert.equal(await repo.gitTrailerEnabled(), true);
  await repo.store.writeAux("config.json", JSON.stringify({ gitMode: "sidecar", trailer: false }) + "\n");
  assert.equal(await (await Repo.open(dir)).gitTrailerEnabled(), false);
});

test("committed mode also writes a .avcs/.gitattributes (objects off the merge path)", async () => {
  const dir = await mkrepo();
  const repo = await Repo.init(dir);
  await repo.setGitMode("committed");
  const ga = await readFile(join(dir, ".avcs", ".gitattributes"), "utf8");
  assert.match(ga, /objects\/\*\* -diff -merge/);
});

test("convergence: objects arriving out-of-band (a git pull) + reindex reproject identically", async () => {
  // Repo A authors its first op.
  const a = await mkrepo();
  const repoA = await Repo.init(a);
  await repoA.setGitMode("committed");
  await mkdir(join(a, "src"), { recursive: true });
  await writeFile(join(a, "src/a.ts"), "export const a = 1\n", "utf8");
  await repoA.commitWorkingTree(a, { message: "a", actor: dev });
  const hash1 = (await repoA.materialize()).treeHash;

  // Repo B is a CLONE of A (shares A's exact objects — not an independent author), and
  // materializes once, which FREEZES its op-log at one op.
  const b = await mkrepo();
  await rm(join(b, ".avcs"), { recursive: true, force: true });
  await cp(join(a, ".avcs"), join(b, ".avcs"), { recursive: true });
  const repoBclone = await Repo.open(b);
  assert.equal((await repoBclone.materialize()).treeHash, hash1, "clone matches A");

  // A advances with a SECOND op.
  await writeFile(join(a, "src/b.ts"), "export const b = 2\n", "utf8");
  await repoA.commitWorkingTree(a, { message: "b", actor: dev });
  const hashA = (await repoA.materialize()).treeHash;
  assert.notEqual(hashA, hash1);

  // The git-pull effect: A's object files land in B's store, but B's git-ignored op-log is
  // untouched, so a bare re-materialize STILL misses the pulled op (the stale-log bug).
  await cp(join(a, ".avcs", "objects"), join(b, ".avcs", "objects"), { recursive: true });
  const repoBstale = await Repo.open(b);
  assert.equal((await repoBstale.materialize()).treeHash, hash1, "stale op-log misses the pulled op");

  // The post-merge recovery — reindex (rebuilds the op-log) THEN reproject — converges B to A.
  const repoB = await Repo.open(b);
  await repoB.reindex();
  assert.equal((await repoB.materialize()).treeHash, hashA, "after reindex B converges to A");
  const files = (await repoB.materializedFiles(await repoB.materialize())).map((f) => f.path).sort();
  assert.deepEqual(files, ["src/a.ts", "src/b.ts"]);
});

test("reindex rebuilds the entity index from scratch and is idempotent", async () => {
  const dir = await mkrepo();
  const repo = await Repo.init(dir);
  await mkdir(join(dir, "src"), { recursive: true });
  await writeFile(join(dir, "src/a.ts"), "export const a = 1\n", "utf8");
  await writeFile(join(dir, "src/b.ts"), "export const b = 1\n", "utf8");
  await repo.commitWorkingTree(dir, { message: "two files", actor: dev });

  // Wipe the index the way a fresh git-pull'd checkout would have none, then rebuild.
  await rm(join(dir, ".avcs", "indexes"), { recursive: true, force: true });
  const r1 = await repo.reindex();
  assert.equal(r1.ops, 2, "indexed both file ops");

  // Idempotent: a second reindex produces the same count and a still-correct tree.
  const r2 = await repo.reindex();
  assert.equal(r2.ops, 2);
  const files = (await repo.materializedFiles(await repo.materialize())).map((f) => f.path).sort();
  assert.deepEqual(files, ["src/a.ts", "src/b.ts"]);
});

// ── worktree-safety: the store is single; the working tree it projects can differ ──────
test("gitSync decouples the single store from the projected working tree (workDir)", async () => {
  const storeDir = await mkrepo();
  const workDir = await mkrepo(); // a SEPARATE working tree (stands in for a git worktree)
  const repo = await Repo.init(storeDir);
  await repo.setGitMode("sidecar");

  await writeFile(join(workDir, "app.ts"), "export const v = 1\n", "utf8");
  const r = await repo.gitSync({ message: "from worktree", actor: dev, workDir });

  assert.deepEqual(r.captured.added, ["app.ts"], "captured the edit from workDir, not storeDir");
  assert.ok(existsSync(join(workDir, "app.ts")), "re-projected back into workDir");
  // The store lives ONLY at storeDir — the working tree never grew its own .avcs.
  assert.ok(existsSync(join(storeDir, ".avcs", "objects")), "objects stay in the single store");
  assert.ok(!existsSync(join(workDir, ".avcs")), "workDir is not a second store (no divergence)");
  // The op is readable from the one store.
  const files = (await repo.materializedFiles(await repo.materialize())).map((f) => f.path);
  assert.deepEqual(files, ["app.ts"]);
});

// docs/20 (#75): a topic branch maps to a converging WORKSPACE, not to a permanently
// diverging line. This test previously asserted the line mapping — that expectation encoded
// the mis-wiring #75 describes, so it is restated here, not weakened: everything about the
// single shared store and the untouched base view is asserted exactly as before.
test("git-sync from a linked git worktree shares one store and maps branch → workspace", { skip: !hasGit }, async () => {
  const main = await mkrepo();
  git(main, "init", "-b", "main");
  git(main, "config", "user.email", "t@t");
  git(main, "config", "user.name", "t");
  const repo = await Repo.init(main);
  await repo.setGitMode("sidecar");

  // Seed an initial commit on main so a worktree branch can fork from HEAD.
  await writeFile(join(main, "base.ts"), "export const base = 1\n", "utf8");
  avcs(main, "git-sync", "-m", "base", "--commit", "--author", "human:dev");

  // A real linked git worktree on its own branch — git's file-based parallel checkout.
  const wt = join(main, "..", `wt-${Date.now()}`);
  git(main, "worktree", "add", "-b", "feature", wt);

  // Edit + sync FROM the worktree. This used to break in sidecar (no .avcs in the worktree).
  await writeFile(join(wt, "feat.ts"), "export const feat = 1\n", "utf8");
  const out = avcs(wt, "git-sync", "-m", "feat work", "--commit", "--author", "human:dev");
  assert.match(out, /checkpoint/, "git-sync from the worktree succeeded");

  // Single store: the worktree never grew its own .avcs (sidecar) — it used main's store.
  assert.ok(!existsSync(join(wt, ".avcs")), "worktree shares the one store, no divergent copy");

  // Branch → workspace: the work is isolated in a `feature` workspace, not in a line.
  const reopened = await Repo.open(main);
  assert.deepEqual((await reopened.listLines()).map((l) => l.name), [], "a topic branch does not mint a line");
  assert.deepEqual(await reopened.workspaceNames(), ["feature"], "it mints a workspace of the branch's name");
  const featFiles = (await reopened.materializedFiles(await reopened.materialize("main", { workspace: "feature" }))).map((f) => f.path).sort();
  assert.deepEqual(featFiles, ["base.ts", "feat.ts"], "the feature workspace = base + the worktree edit");
  const mainFiles = (await reopened.materializedFiles(await reopened.materialize("main"))).map((f) => f.path);
  assert.deepEqual(mainFiles, ["base.ts"], "the base view is unaffected by the worktree's edit");
  // Unlike a line, this work can converge: landing it merges the ops onto base.
  await reopened.landWorkspace("feature");
  assert.deepEqual(
    (await reopened.materializedFiles(await reopened.materialize("main"))).map((f) => f.path).sort(),
    ["base.ts", "feat.ts"],
    "land joins the workspace's ops to the base view (docs/20 §3.4)",
  );

  await rm(wt, { recursive: true, force: true });
});

test("git-sync honors .avcsignore — ignored dirs/files are not captured as ops (issue #10)", async () => {
  const dir = await mkrepo();
  const repo = await Repo.init(dir);
  await repo.setGitMode("sidecar");

  await mkdir(join(dir, "src"), { recursive: true });
  await writeFile(join(dir, "src/app.ts"), "export const v = 1\n", "utf8");
  // junk that must never become ops: a whole ignored dir + an extension glob
  await mkdir(join(dir, "node_modules/pkg"), { recursive: true });
  await writeFile(join(dir, "node_modules/pkg/index.js"), "module.exports = 1\n", "utf8");
  await writeFile(join(dir, "debug.log"), "noise\n", "utf8");
  await writeFile(join(dir, ".avcsignore"), "node_modules/\n*.log\n", "utf8");

  const r = await repo.gitSync({ message: "init", actor: dev });
  assert.ok(r.captured.added.includes("src/app.ts"), "source file captured");
  assert.ok(!r.captured.added.some((p) => p.startsWith("node_modules/")), "node_modules/ pruned, not captured");
  assert.ok(!r.captured.added.some((p) => p.endsWith(".log")), "*.log ignored, not captured");
});

test("git-sync respects an injected ignore predicate — the CLI's git check-ignore bridge (issue #10)", async () => {
  const dir = await mkrepo();
  const repo = await Repo.init(dir);
  await repo.setGitMode("sidecar");

  await mkdir(join(dir, "build"), { recursive: true });
  await writeFile(join(dir, "build/out.js"), "1\n", "utf8");
  await writeFile(join(dir, "keep.ts"), "export const k = 1\n", "utf8");

  // The CLI bridge injects a predicate derived from `git check-ignore`; simulate it marking build/ ignored.
  const r = await repo.gitSync({
    message: "init",
    actor: dev,
    ignorePredicate: (rel) => rel === "build" || rel.startsWith("build/"),
  });
  assert.ok(r.captured.added.includes("keep.ts"), "non-ignored file captured");
  assert.ok(!r.captured.added.some((p) => p.startsWith("build/")), "injected predicate prunes build/");
});

// #33: a git-bridge hook must never hard-block git. With a deadline that the ingest
// cannot possibly meet, the pre-commit hook fails open: git commit completes (with a
// warning) instead of hanging or aborting.
test("issue #33: an exceeded hook deadline fails open — git commit still completes", { skip: !hasGit }, async () => {
  const dir = await mkrepo();
  execFileSync("git", ["init", "-q"], { cwd: dir });
  execFileSync("git", ["config", "user.email", "t@example.com"], { cwd: dir });
  execFileSync("git", ["config", "user.name", "Tester"], { cwd: dir });
  // `avcs init` installs the bridge hooks into .git/hooks for this repo.
  avcs(dir, "init");
  await writeFile(join(dir, "a.txt"), "hello\n", "utf8");
  execFileSync("git", ["add", "-A"], { cwd: dir });

  // 1ms is far below any real ingest → the pre-commit hook is guaranteed to time out.
  const res = spawnSync("git", ["commit", "-m", "first"], {
    cwd: dir,
    env: { ...process.env, AVCS_HOOK_TIMEOUT_MS: "1" },
    encoding: "utf8",
  });

  assert.equal(res.status, 0, `commit must succeed (fail open), got status ${res.status}: ${res.stderr}`);
  assert.match(res.stderr, /#33|proceeding without|timed out|exceeded/i, "warns that audit capture was skipped");
  const log = execFileSync("git", ["log", "--oneline"], { cwd: dir }).toString();
  assert.match(log, /first/, "the commit landed despite the hook timing out");
});

test(
  "issue #64: a timed-out hook exits promptly instead of finishing the abandoned ingest",
  { skip: !hasGit },
  async () => {
    const dir = await mkrepo();
    execFileSync("git", ["init", "-q"], { cwd: dir });
    execFileSync("git", ["config", "user.email", "t@example.com"], { cwd: dir });
    execFileSync("git", ["config", "user.name", "Tester"], { cwd: dir });
    avcs(dir, "init");

    // The ingest must still be running when the deadline fires, however fast the machine is,
    // so it is made to wait for something instead of being made large: past this many ops,
    // materializing persists the base snapshot under a lock, and the test holds that lock.
    for (let i = 0; i < Repo.AUTO_COMPACT_DELTA; i++) {
      await writeFile(join(dir, `f${i}.txt`), `${i}\n`, "utf8");
    }
    execFileSync("git", ["add", "-A"], { cwd: dir });

    const deadlineMs = 300;
    const repo = await Repo.open(dir);
    const { res, elapsed } = await repo.store.withLock("snapshot:main", async () => {
      const started = Date.now();
      const res = spawnSync("git", ["commit", "-m", "bulk"], {
        cwd: dir,
        env: { ...process.env, AVCS_HOOK_TIMEOUT_MS: String(deadlineMs) },
        encoding: "utf8",
      });
      return { res, elapsed: Date.now() - started };
    });

    assert.equal(res.status, 0, `commit must succeed (fail open): ${res.stderr}`);
    assert.match(res.stderr, /exceeded|proceeding without/i, "warns that capture was skipped");
    // Generous headroom for process spawn + git's own work; the point is that the
    // commit does not wait for the abandoned ingest, which gives up on the lock after 10s.
    const budget = deadlineMs + 4000;
    assert.ok(
      elapsed < budget,
      `commit should return shortly after the deadline, took ${elapsed}ms (budget ${budget}ms)`,
    );
  },
);
