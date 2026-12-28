// TS ↔ Rust — 체크포인트의 파일은 두 구현에서 같다.
import { after, test } from "node:test";
import assert from "node:assert/strict";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Repo } from "../../reference/src/api/repo.ts";
import type { Actor } from "../../reference/src/objects/types.ts";
import { rust } from "./_xcheck.ts";

const scratch = await mkdtemp(join(tmpdir(), "avcs-cross-file-"));
after(() => rm(scratch, { recursive: true, force: true }));

test("체크포인트의 파일은 두 구현에서 같다", async () => {
  const dir = join(scratch, "repo");
  const repo = await Repo.init(dir);
  const actor: Actor = { kind: "ai_agent", id: "ai:a" };
  const intentOid = await repo.createIntent({ title: "one", owner: "human:h" });
  const sessionOid = await repo.startSession({ intentOid, actor });
  const write = async (path: string, content: string | Uint8Array, base?: string, causalDeps: string[] = []): Promise<string> => repo.proposeOperation({
    sessionOid, intentOid, actor, target: { entityKind: "file", entityId: path }, declaredPurpose: "p", causalDeps,
    body: { kind: base === undefined ? "put_file" : "edit_file", path, blobOid: await repo.putBlob(content), ...(base === undefined ? {} : { baseBlobOid: await repo.putBlob(base) }) },
  });
  const lines = "1\n2\n3\n4\n5\n";
  const first = await write("merged", lines);
  await write("merged", lines.replace("1", "one"), lines, [first]);
  await write("merged", lines.replace("5", "다섯"), lines, [first]);
  const base = await write("edited", lines);
  await write("edited", "new\n", lines, [base]);
  await write("empty", "");
  await write("dir/한글 🙂.bin", Uint8Array.from({ length: 1000 }, (_, i) => i % 256));
  // 조각으로 나뉘는 크기
  await write("large", Uint8Array.from({ length: Repo.CHUNK_THRESHOLD + 12_345 }, (_, i) => (i * i) % 251));

  const checkpoint = await repo.createCheckpoint("main", "c");
  const files = await repo.materializedBytes(await repo.materialize("main"));
  assert.equal(files.length, 5);
  // 뒤에 온 작업은 섞이지 않는다.
  await write("later", "x");
  await write("empty", "x");
  const read = (path: string): Promise<unknown> => rust("file", { dir, roots: [], view: "main", checkpoint, path });
  for (const { path, bytes } of files) assert.deepEqual(await read(path), { hex: bytes.toString("hex") }, path);
  assert.equal(files.find((f) => f.path === "merged")!.bytes.toString(), "one\n2\n3\n4\n다섯\n");
  for (const path of ["later", "dir", ""]) assert.deepEqual(await read(path), { hex: null }, path);
});
