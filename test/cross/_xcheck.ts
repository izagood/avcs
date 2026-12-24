// Rust 구현을 부르는 길 — crates/avcs-store/examples/xcheck.rs 와 한 줄 JSON 으로 말한다.
import { after } from "node:test";
import { spawn } from "node:child_process";
import { fileURLToPath } from "node:url";
import { Buffer } from "node:buffer";

const BIN = process.env.AVCS_XCHECK_BIN ?? fileURLToPath(new URL("../../target/debug/examples/xcheck", import.meta.url));
const child = spawn(BIN, { stdio: ["pipe", "pipe", "inherit"] });
/** 줄은 `\n` 으로만 가른다 — node:readline 은 U+2028 도 줄바꿈으로 쳐서 답이 쪼개진다. */
async function* linesOf(input: AsyncIterable<Buffer>): AsyncGenerator<string> {
  let chunks: Buffer[] = [];
  for await (let chunk of input) {
    for (let i; (i = chunk.indexOf(10)) >= 0; chunk = chunk.subarray(i + 1)) {
      yield Buffer.concat([...chunks, chunk.subarray(0, i)]).toString("utf8");
      chunks = [];
    }
    chunks.push(chunk);
  }
}
const answers = linesOf(child.stdout);
let queue: Promise<unknown> = Promise.resolve();
/** 요청 하나를 보내고 답 한 줄을 받는다. 답은 순서대로 오므로 부름을 줄 세운다. */
export function rust<T = unknown>(cmd: string, args: Record<string, unknown> = {}): Promise<T> {
  const next = queue.then(async () => {
    child.stdin.write(`${JSON.stringify({ cmd, ...args })}\n`);
    const line = await answers.next();
    if (line.done) throw new Error("xcheck 가 죽었다");
    const { ok, err } = JSON.parse(line.value) as { ok: T; err?: string };
    if (err !== undefined) throw new Error(`rust: ${err}`);
    return ok;
  });
  queue = next.catch(() => undefined);
  return next;
}
after(() => child.stdin.end());

export function mulberry32(seed: number): () => number {
  let a = seed >>> 0;
  return () => { a |= 0; a = (a + 0x6d2b79f5) | 0; let t = Math.imul(a ^ (a >>> 15), 1 | a); t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t; return ((t ^ (t >>> 14)) >>> 0) / 4294967296; };
}
