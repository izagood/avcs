// install.sh as `curl … | bash` runs it: the release that was asked for is installed after its
// checksum was checked, or nothing changes. Releases come from a server in this process.
import { test } from "node:test";
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const SCRIPT = readFileSync(join(dirname(fileURLToPath(import.meta.url)), "..", "install.sh"), "utf8");
const ARCHIVE = "avcs-x86_64-unknown-linux-gnu.tar.gz";

async function setup() {
  const root = mkdtempSync(join(tmpdir(), "avcs-install-"));
  const files = new Map<string, Buffer>();
  let latest: string | undefined;
  const server = createServer((req, res) => {
    const path = req.url ?? "";
    const file = files.get(path);
    if (path === "/latest") res.writeHead(302, { location: latest ? `/tag/v${latest}` : "/" }).end();
    else if (path === "/" || path.startsWith("/tag/")) res.end("page");
    else if (file) res.end(file);
    else res.writeHead(404).end();
  });
  await new Promise<void>((done) => server.listen(0, "127.0.0.1", done));

  // The same machine everywhere, whatever runs the tests.
  const tools = join(root, "tools");
  mkdirSync(tools);
  const tool = (name: string, body: string) => {
    writeFileSync(join(tools, name), `#!/bin/sh\n${body}\n`);
    chmodSync(join(tools, name), 0o755);
  };
  const machine = (os: string, arch: string) => tool("uname", `[ "$1" = -s ] && echo ${os} || echo ${arch}`);
  machine("Linux", "x86_64");
  tool("sysctl", "exit 1");

  const release = (version: string, script = `echo "avcs ${version}"`) => {
    const dir = mkdtempSync(join(root, "pack-"));
    writeFileSync(join(dir, "avcs"), `#!/bin/sh\n${script}\n`);
    chmodSync(join(dir, "avcs"), 0o755);
    execFileSync("tar", ["-czf", ARCHIVE, "avcs"], { cwd: dir });
    const archive = readFileSync(join(dir, ARCHIVE));
    const sum = createHash("sha256").update(archive).digest("hex");
    files.set(`/download/v${version}/${ARCHIVE}`, archive);
    files.set(`/download/v${version}/SHA256SUMS`, Buffer.from(`${"0".repeat(64)}  other.tar.gz\n${sum}  ${ARCHIVE}\n`));
    latest = version;
  };

  const bin = join(root, "bin");
  const temp = join(root, "tmp");
  mkdirSync(temp);
  return {
    root, bin, files, machine, release,
    install(args: string[] = [], env: NodeJS.ProcessEnv = {}) {
      const child = spawn("bash", ["-s", "--", ...args], {
        cwd: root,
        env: {
          PATH: `${tools}:${process.env.PATH}`, HOME: join(root, "home"), TMPDIR: temp, AVCS_BIN_DIR: bin,
          AVCS_RELEASES_URL: `http://127.0.0.1:${(server.address() as AddressInfo).port}`, ...env,
        },
      });
      let stdout = "";
      let stderr = "";
      child.stdout.on("data", (d) => (stdout += d));
      child.stderr.on("data", (d) => (stderr += d));
      child.stdin.end(SCRIPT);
      return new Promise<{ status: number | null; stdout: string; stderr: string }>((done) =>
        child.on("close", (status) => {
          assert.deepEqual(readdirSync(temp), [], "left temporary files");
          if (existsSync(bin)) assert.deepEqual(readdirSync(bin).filter((f) => f.startsWith(".")), []);
          done({ status, stdout, stderr });
        }));
    },
    run: (name = "avcs") => execFileSync(join(bin, name), ["version"], { encoding: "utf8" }).trim(),
    done: () => {
      server.closeAllConnections();
      server.close();
      rmSync(root, { recursive: true, force: true });
    },
  };
}

test("install.sh installs the latest release or the one asked for, and upgrades", async () => {
  const s = await setup();
  try {
    s.release("1.0.0");
    let r = await s.install();
    assert.equal(r.status, 0, r.stderr);
    assert.equal(s.run(), "avcs 1.0.0");
    s.release("1.1.0-rc.1");
    s.release("1.1.0");
    for (const [args, env, want] of [
      [[], {}, "1.1.0"], [["--version", "1.0.0"], {}, "1.0.0"], [["--version", "v1.1.0-rc.1"], {}, "1.1.0-rc.1"],
      [[], { AVCS_VERSION: "1.0.0" }, "1.0.0"],
    ] as [string[], NodeJS.ProcessEnv, string][]) {
      r = await s.install(args, env);
      assert.equal(r.status, 0, r.stderr);
      assert.equal(s.run(), `avcs ${want}`);
    }
    assert.equal((await s.install(["--name", "avcs-dev"])).status, 0);
    assert.equal(s.run("avcs-dev"), "avcs 1.1.0");
    assert.equal(s.run(), "avcs 1.0.0");
  } finally {
    s.done();
  }
});

test("install.sh changes nothing when a release cannot be trusted or fetched", async () => {
  const s = await setup();
  try {
    let r = await s.install();
    assert.equal(r.status, 1);
    assert.match(r.stderr, /there is no release/);
    assert.ok(!existsSync(s.bin));

    s.release("1.0.0");
    assert.equal((await s.install()).status, 0);
    const base = "/download/v2.0.0/";
    const cases: [string, () => void, RegExp][] = [
      ["changed archive", () => s.files.set(base + ARCHIVE, Buffer.concat([s.files.get(base + ARCHIVE)!, Buffer.from("x")])), /checksum of .* is wrong/],
      ["no checksum", () => s.files.set(base + "SHA256SUMS", Buffer.from(`${"0".repeat(64)}  other.tar.gz\n`)), /has no checksum/],
      ["empty checksums", () => s.files.set(base + "SHA256SUMS", Buffer.alloc(0)), /has no checksum/],
      ["no SHA256SUMS", () => s.files.delete(base + "SHA256SUMS"), /could not download SHA256SUMS/],
      ["no archive", () => s.files.delete(base + ARCHIVE), /could not download avcs-/],
      ["does not run", () => s.release("2.0.0", "exit 127"), /does not run on this system/],
      ["another version", () => s.release("2.0.0", "echo avcs 1.9.0"), /says 'avcs 1.9.0'/],
    ];
    for (const [name, breakIt, message] of cases) {
      s.release("2.0.0");
      breakIt();
      r = await s.install();
      assert.equal(r.status, 1, name);
      assert.match(r.stderr, message, name);
      assert.equal(s.run(), "avcs 1.0.0", name);
    }
  } finally {
    s.done();
  }
});

test("install.sh refuses a machine without a build and options it cannot follow", async () => {
  const s = await setup();
  try {
    s.release("1.0.0");
    for (const args of [["--version", ""], ["--bin-dir", ""], ["--name", ""], ["--name", "../avcs"], ["--version", "main"], ["--ref", "main"], ["--dir", "x"], ["--other"]]) {
      assert.notEqual((await s.install(args)).status, 0, args.join(" "));
    }
    assert.equal((await s.install([], { AVCS_REF: "main" })).status, 1);
    for (const [os, arch] of [["Darwin", "x86_64"], ["Linux", "riscv64"], ["FreeBSD", "amd64"]]) {
      s.machine(os!, arch!);
      const r = await s.install();
      assert.equal(r.status, 1);
      assert.match(r.stderr, /there is no build for/);
    }
    assert.ok(!existsSync(s.bin));
  } finally {
    s.done();
  }
});
