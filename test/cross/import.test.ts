// TS ↔ Rust 가져오기 차분 시험 — 같은 git 이력을 같은 때에 가져오면 오브젝트·oid·로그·색인·ref 가 모두 같아야 한다.
//
//   AVCS_CROSS_SEED=<seed> npm run cross        그 seed 만
import { after, mock, test } from "node:test";
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { randomInt } from "node:crypto";
import { chmod, cp, mkdir, mkdtemp, rm, symlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { Repo } from "../../reference/src/api/repo.ts";
import { defaultPolicy } from "../../reference/src/reducer/policy.ts";
import { importGitHistory } from "../../reference/src/importer/gitHistory.ts";
import type { Actor } from "../../reference/src/objects/types.ts";
import { mulberry32, rust } from "./_xcheck.ts";

type Answer = { result: unknown; leftOut: string[]; seen: [number, string][] };

const ONE = process.env.AVCS_CROSS_SEED;
/** git 을 커밋마다 여러 번 부르므로, 경우마다 고정한 seed 하나와 새로 뽑은 seed 하나만 돌린다. */
const seedsOf = (nth: number): number[] => (ONE !== undefined ? [Number(ONE)] : [nth, randomInt(2 ** 32)]);

const scratch = await mkdtemp(join(tmpdir(), "avcs-cross-import-"));
after(() => rm(scratch, { recursive: true, force: true }));
const AT = Date.UTC(2026, 0, 2, 3, 4, 5, 6);
mock.timers.enable({ apis: ["Date"], now: AT });
after(() => mock.timers.reset());

const STEPS = 10;
const PATHS = ["a.txt", "b.txt", "dir/c d.txt", "dir/한글.md", "dir/\u{1F600}", "x\ny", "back\\slash", "dir/deep/e", "-f", "\"q\""];
const PEOPLE = [["Imp Orter", "imp@example.invalid"], ["하나", "h@example.invalid"], ["No Mail", ""]];
const MESSAGES = [
  "one line", "subject\n\nbody\n\nmore  \n\n", "two\nlines of subject\n\nCo-authored-by: Pair <pair@example.invalid>\nco-authored-by:  A <B> <> \n",
  "제목 \u{1F600}\n\nCo-Authored-By: <x@example.invalid>\nCo-authored-by: <<y>\nCo-authored-by: Z z@z\n", "tail\u00a0\ufeff", "Co-authored-by: Subject Only <s@example.invalid>",
];

const git = (dir: string, args: string[], env: Record<string, string> = {}, input?: string): string =>
  execFileSync("git", ["-C", dir, "-c", "core.quotePath=false", "-c", "commit.gpgsign=false", ...args], { encoding: "utf8", input, env: { ...process.env, ...env }, stdio: ["pipe", "pipe", "pipe"] });

/** 파일을 고치고 지우고 옮기고, 가지를 내고 합친 git 저장소. */
async function history(dir: string, seed: number): Promise<void> {
  const float = mulberry32(seed);
  const int = (n: number): number => Math.floor(float() * n);
  const chance = (p: number): boolean => float() < p;
  const pick = <T,>(xs: readonly T[]): T => xs[int(xs.length)]!;
  await mkdir(dir, { recursive: true });
  git(dir, ["init", "-q", "-b", "main"]);
  const commit = (n: number): void => {
    git(dir, ["add", "-A"]);
    const [name, email] = pick(PEOPLE) as [string, string];
    const date = `${1_700_000_000 + n * 1000} ${pick(["+0000", "+0900", "-0330"])}`;
    const who = { GIT_AUTHOR_NAME: name, GIT_AUTHOR_EMAIL: email, GIT_AUTHOR_DATE: date, GIT_COMMITTER_NAME: "c", GIT_COMMITTER_EMAIL: "c@example.invalid", GIT_COMMITTER_DATE: date };
    const message = chance(0.1) ? "" : pick(MESSAGES);
    git(dir, ["commit", "-q", "--allow-empty", "--allow-empty-message", "--cleanup=verbatim", "-F", "-"], who, message);
  };
  const change = async (): Promise<void> => {
    for (let i = int(4); i >= 0; i--) {
      const path = join(dir, pick(PATHS));
      if (chance(0.25)) { await rm(path, { force: true, recursive: true }); continue; }
      await mkdir(dirname(path), { recursive: true });
      await rm(path, { force: true });
      if (chance(0.1)) { await symlink("a.txt", path); continue; }
      const size = chance(0.05) ? 300_000 : int(40);
      await writeFile(path, chance(0.3) ? Buffer.from(Array.from({ length: size }, () => int(256))) : `line ${int(5)}\n`.repeat(int(5)));
      if (chance(0.1)) await chmod(path, 0o755);
    }
  };
  let n = 0;
  for (let step = 0; step < STEPS; step++) {
    if (step > 0 && chance(0.2)) {
      git(dir, ["checkout", "-q", "-b", `side-${step}`]);
      await writeFile(join(dir, `side-${step}`), "s");
      commit(n++);
      git(dir, ["checkout", "-q", "main"]);
      await change();
      commit(n++);
      git(dir, ["-c", "user.name=m", "-c", "user.email=m@example.invalid", "merge", "-q", "--no-ff", "-m", `merge ${step}`, `side-${step}`],
        { GIT_AUTHOR_DATE: "1700000000 +0000", GIT_COMMITTER_DATE: "1700000000 +0000" });
    } else {
      await change();
      commit(n++);
    }
  }
}

type Set = { line?: string; ref?: string; actor?: Actor };
type Prepare = (repo: Repo) => Promise<unknown>;

/** 두 저장소에 가져오고, 저장소가 통째로 같은지 본다. */
async function same(name: string, source: string, options: Set = {}, prepare?: Prepare): Promise<Answer> {
  const [a, b] = [join(scratch, `${name}-ts`), join(scratch, `${name}-rust`)];
  const repo = await Repo.init(a);
  await prepare?.(repo);
  await cp(a, b, { recursive: true });
  const seen: [number, string][] = [];
  const { ref, line, actor } = options;
  const target = ref === undefined ? source : source.endsWith(".bundle") ? { bundle: source, ref } : { dir: source, ref };
  const result = await importGitHistory(repo, target, { line, actor, onCommit: (n, sha) => seen.push([n, sha]) });
  const answer = await rust<Answer>("import", { dir: b, source, ref, line, actor: actor ?? null, at: AT, roots: [] });
  assert.deepEqual(answer, { result, leftOut: [], seen }, name);
  const keys = [...PATHS, "base", ...Array.from({ length: STEPS }, (_, i) => `side-${i}`)].map((p) => `file:${p}`);
  const dump = (dir: string): Promise<unknown> => rust("dump", { dir, keys });
  assert.deepEqual(await dump(b), await dump(a), name);
  return answer;
}

const dev: Actor = { kind: "human", id: "human:dev" };
const put = async (repo: Repo, path: string, content: string, causalDeps: string[] = [], line?: string): Promise<string> => {
  const intentOid = await repo.createIntent({ title: "t", owner: dev.id });
  const sessionOid = await repo.startSession({ intentOid, actor: dev });
  return repo.proposeFileWrite({ sessionOid, intentOid, actor: dev, path, content, declaredPurpose: "p", causalDeps, line });
};

const CASES: Record<string, { options?: Set; bundle?: boolean; prepare?: Prepare }> = {
  "빈 저장소": {},
  "묶음에서 고른 ref": { bundle: true, options: { ref: "main~3", actor: dev } },
  // 아래는 줄을 접어 봐야 무엇 위에 쌓을지 안다.
  "이미 작업이 있는 저장소": { prepare: async (repo) => { await put(repo, "a.txt", "1"); await put(repo, "base", "2"); } },
  "다투는 작업이 있는 저장소": { prepare: async (repo) => { await put(repo, "a.txt", "1"); await put(repo, "a.txt", "2"); } },
  "다른 줄": { options: { line: "side" }, prepare: async (repo) => { await put(repo, "base", "1"); await repo.createLine("side", "main"); } },
  "지우는 데 사람이 있어야 하는 정책": {
    prepare: (repo) => repo.setPolicy({ ...defaultPolicy(), rules: [{ name: "deletes", when: { opKind: "delete_file" }, effect: { type: "require_human" } }] }),
  },
};

for (const [nth, [name, { options, bundle, prepare }]] of Object.entries(CASES).entries()) {
  for (const seed of seedsOf(nth)) {
    test(`같은 git 이력을 가져오면 저장소가 같다: ${name} (seed ${seed})`, async () => {
      const at = `${nth}-${seed}`, dir = join(scratch, `git-${at}`), file = join(scratch, `${at}.bundle`);
      await history(dir, seed);
      if (bundle) git(dir, ["bundle", "create", "-q", file, "--all"]);
      const { result } = await same(at, bundle ? file : dir, options, prepare);
      if (!bundle) assert.ok((result as { commits: number }).commits >= STEPS);
    });
  }
}
