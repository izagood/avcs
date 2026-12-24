// install.sh in one-liner mode (`curl … | bash`): the ref the user asked for is what gets
// installed, or nothing is. Everything runs against a throwaway origin and HOME.
import { test } from "node:test";
import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import { chmodSync, copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const SCRIPT_PATH = join(dirname(fileURLToPath(import.meta.url)), "..", "install.sh");
const SCRIPT = readFileSync(SCRIPT_PATH, "utf8");

function setup() {
  const root = mkdtempSync(join(tmpdir(), "avcs-install-"));
  const env: NodeJS.ProcessEnv = {
    PATH: process.env.PATH,
    HOME: join(root, "home"),
    AVCS_NODE: process.execPath,
    GIT_CONFIG_NOSYSTEM: "1",
    GIT_CONFIG_GLOBAL: "/dev/null",
  };
  const origin = join(root, "origin");
  mkdirSync(join(origin, "src"), { recursive: true });
  const git = (...args: string[]) =>
    execFileSync("git", ["-c", "user.name=t", "-c", "user.email=t@example.com", ...args], {
      cwd: origin, env, encoding: "utf8", stdio: ["ignore", "pipe", "ignore"],
    }).trim();
  const commit = (label: string) => {
    writeFileSync(join(origin, "src", "cli.ts"), `console.log(${JSON.stringify(label)});\n`);
    writeFileSync(join(origin, ".dotfile"), label);
    git("add", "-A");
    git("commit", "-qm", label);
    return git("rev-parse", "HEAD");
  };
  git("init", "-q");
  git("symbolic-ref", "HEAD", "refs/heads/main");
  const first = commit("first");
  commit("tagged");
  git("tag", "v1");
  git("switch", "-qc", "dev");
  commit("dev");
  git("switch", "-q", "main");
  commit("main");
  // The same name as a branch and a tag: a new install and an update must agree.
  git("branch", "both", "dev");
  git("tag", "both", "v1");

  const dir = join(root, "checkout");
  const launcher = join(root, "bin", "avcs");
  return {
    root, dir, launcher, first, env,
    install(ref?: string) {
      const args = ["-s", "--", "--dir", dir, "--bin-dir", join(root, "bin"), ...(ref !== undefined ? ["--ref", ref] : [])];
      return spawnSync("bash", args, {
        input: SCRIPT, cwd: root, encoding: "utf8",
        env: { ...env, AVCS_REPO_URL: `file://${origin}` },
      });
    },
    run: () => execFileSync(launcher, { env, encoding: "utf8" }).trim(),
    done: () => rmSync(root, { recursive: true, force: true }),
  };
}

const MISSING = ["no-such-ref", "0123456789abcdef0123456789abcdef01234567", "main:x", "+main"];

test("install.sh installs exactly the ref asked for, new or updating", () => {
  const s = setup();
  try {
    const cases: [string | undefined, string][] = [
      [undefined, "main"], ["dev", "dev"], ["v1", "tagged"], [s.first, "first"], ["both", "dev"],
    ];
    for (const [ref, want] of cases) {
      rmSync(s.dir, { recursive: true, force: true });
      const fresh = s.install(ref);
      assert.equal(fresh.status, 0, fresh.stderr);
      assert.equal(s.run(), want, `new install of ${ref}`);
      assert.deepEqual(readdirSync(s.dir).sort(), [".dotfile", ".git", "src"]);
    }
    for (const [ref, want] of [...cases, ...cases.slice(0, 1)]) {
      const update = s.install(ref);
      assert.equal(update.status, 0, update.stderr);
      assert.equal(s.run(), want, `update to ${ref}`);
    }
  } finally {
    s.done();
  }
});

test("install.sh stops when the ref cannot be fetched, and a retry is clean", () => {
  const s = setup();
  try {
    for (const ref of [...MISSING, s.first.slice(0, 10)]) {
      for (let i = 0; i < 2; i++) {
        const r = s.install(ref);
        assert.equal(r.status, 1, `${ref}: ${r.stdout}`);
        assert.match(r.stderr, /avcs install: /);
        assert.ok(!existsSync(s.dir) && !existsSync(s.launcher), `${ref} left something behind`);
      }
    }
    assert.equal(s.install("v1").status, 0);
    for (const ref of [...MISSING, s.first.slice(0, 10)]) {
      assert.equal(s.install(ref).status, 1, ref);
      assert.equal(s.run(), "tagged", `${ref} moved the existing checkout`);
    }
  } finally {
    s.done();
  }
});

test("install.sh keeps a directory the user already had", () => {
  const s = setup();
  try {
    // Empty: usable, and still there after a failure.
    mkdirSync(s.dir);
    assert.equal(s.install("no-such-ref").status, 1);
    assert.deepEqual(readdirSync(s.dir), []);
    // What a killed run leaves does not block the next one.
    mkdirSync(join(s.dir, ".avcs-install.killed"));
    assert.equal(s.install("v1").status, 0);
    assert.equal(s.run(), "tagged");

    rmSync(s.dir, { recursive: true });
    rmSync(s.launcher);
    mkdirSync(s.dir);
    writeFileSync(join(s.dir, "notes.txt"), "mine");
    assert.equal(s.install("v1").status, 1);
    assert.deepEqual(readdirSync(s.dir), ["notes.txt"]);
    assert.ok(!existsSync(s.launcher));
  } finally {
    s.done();
  }
});

test("install.sh fails on an empty option value", () => {
  const s = setup();
  try {
    assert.equal(s.install("v1").status, 0);
    assert.notEqual(s.install("").status, 0);
    assert.equal(s.run(), "tagged");
    for (const option of ["--dir", "--bin-dir", "--name"]) {
      const r = spawnSync("bash", ["-s", "--", option, ""], { input: SCRIPT, cwd: s.root, env: s.env, encoding: "utf8" });
      assert.notEqual(r.status, 0, option);
    }
  } finally {
    s.done();
  }
});

test("install.sh refuses a directory it cannot list", { skip: process.getuid?.() === 0 && "root can list anything" }, () => {
  const s = setup();
  try {
    mkdirSync(s.dir);
    writeFileSync(join(s.dir, ".dotfile"), "mine");
    chmodSync(s.dir, 0o300);
    const r = s.install("v1");
    chmodSync(s.dir, 0o700);
    assert.equal(r.status, 1, r.stdout);
    assert.deepEqual(readdirSync(s.dir), [".dotfile"]);
    assert.equal(readFileSync(join(s.dir, ".dotfile"), "utf8"), "mine");
    assert.ok(!existsSync(s.launcher));
  } finally {
    s.done();
  }
});

test("install.sh in a checkout installs it as it is and refuses a ref", () => {
  const s = setup();
  try {
    assert.equal(s.install("v1").status, 0);
    rmSync(s.launcher);
    copyFileSync(SCRIPT_PATH, join(s.dir, "install.sh"));
    const local = (args: string[], env = {}) =>
      spawnSync("bash", ["install.sh", "--bin-dir", join(s.root, "bin"), ...args], {
        cwd: s.dir, env: { ...s.env, ...env }, encoding: "utf8",
      });
    assert.equal(local(["--ref", "dev"]).status, 1);
    assert.equal(local([], { AVCS_REF: "dev" }).status, 1);
    assert.ok(!existsSync(s.launcher));
    assert.equal(local([]).status, 0);
    assert.equal(s.run(), "tagged");
  } finally {
    s.done();
  }
});
