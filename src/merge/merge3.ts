// Language-neutral N-way 3-way text merge — the ONLY merge primitive in the core.
//
// avcs has no code-structure awareness. This module merges *text*: a base and N
// concurrent variants (each the full content one operation produced from that base).
// It diffs each variant against the base at the LINE level, then composes the changes:
// disjoint hunks all apply (auto-merge); overlapping hunks from different variants
// become a ConflictRegion the reducer's policy resolves. No symbols, no language — the
// same path runs for python, rust, json, markdown, anything.
//
// Determinism: same (base, variants in canonical order) ⇒ identical output on every
// replica. The algorithm version is pinned into MATERIALIZER_VERSION so a different
// merge implementation cannot silently diverge a replica's tree.

// 0.2.0 — file identity (docs/19). The merge of a single file's TEXT is unchanged; what
// changed is which file a content op applies to: the reducer now resolves paths through the
// rename closure, so an op set containing `rename_file` can reduce to a different (and
// correct) tree than it did at 0.1.0. A rename-free op set is byte-identical either way.
// The stamp moves so a replica still on the older substrate cannot silently disagree about
// a rename-bearing one — `Checkpoint.materializerVersion` makes the mismatch explicit.
// 0.3.0 — region arbitration (docs/22). The line merge itself is unchanged; what changed is
// who wins a CONTENDED region. It used to be the lowest side index, i.e. whichever op the
// canonical order applied first (first-write-wins). The reducer now injects an `arbitrate`
// callback that answers from the policy engine's score, so a verified change can no longer
// lose a region to an unverified one. An op set whose hunks never overlap produces no
// ConflictRegion, never calls the arbiter, and materializes byte-identically.
// 0.3.1 — pure deletions no longer leave a blank line. `renderSpan` returns lines instead of
// joined text: `"".split("\n")` is `[""]`, so a fully deleted span used to materialize as one
// empty line. An op set whose changes are all replacements/insertions is byte-identical either
// way; one containing a pure deletion materializes DIFFERENTLY (correctly) now, so the stamp
// moves — a replica on the older substrate must not silently disagree about that tree.
// 0.4.0 — identical-effect heads are agreement, not a tie (#176). The change is in the reducer's
// group decision, not in the text merge, but `MATERIALIZER_VERSION` derives from this stamp and
// the tree it projects changes: a key whose heads wrote the same blob (or all deleted it) used to
// land in `needs_decision` and project nothing (or the pre-delete content); it now projects that
// blob (or the deletion). Any store holding such a tie reduces differently, so the stamp moves.
// 0.4.1 — merged content and stored blobs are told apart. The line merge is unchanged; what changed
// is the oid the reducer gives to some merged content. Ordinary histories are byte-identical.
export const MERGE3_VERSION = "text3/0.4.1";

/** A maximal changed segment: base lines [start,end) are replaced by `lines`. */
interface Hunk {
  start: number; // base line index (inclusive)
  end: number; // base line index (exclusive); start==end ⇒ pure insertion
  lines: string[]; // replacement lines
  side: number; // which variant produced it (canonical index)
}

/** One side's rendering of a contended base span (for policy/human to choose among). */
export interface ConflictOption {
  /** Variant indices that produced this exact text (agreement collapses duplicates). */
  sides: number[];
  text: string;
}

/** A base span multiple variants changed incompatibly. Positions are in MERGED lines. */
export interface ConflictRegion {
  baseStart: number; // base line index (inclusive)
  baseEnd: number; // base line index (exclusive)
  base: string; // original base text of the span
  options: ConflictOption[]; // distinct variant renderings, ordered by lowest side index
  /** Line offset of this region within `merged` (where `base` text was emitted). */
  mergedStart: number;
}

export interface Merge3Result {
  /** True iff every change composed without an unresolved overlap. */
  clean: boolean;
  /**
   * The merged text. Non-conflicting changes are applied. For each ConflictRegion the
   * BASE text is emitted (so `merged` is always a valid, replayable file); the reducer
   * substitutes the policy/human-chosen option per region to form the final blob.
   */
  merged: string;
  conflicts: ConflictRegion[];
  /** Set when line-merge was unsafe (binary / oversized): result is atomic, not merged. */
  atomic?: boolean;
}

const MAX_LINES = 50_000; // beyond this, line-DP cost isn't worth it → atomic compare.
const isBinary = (s: string): boolean => s.includes("\u0000");

const splitLines = (s: string): string[] => s.split("\n");
const joinLines = (a: string[]): string => a.join("\n");

export interface Merge3Opts {
  /**
   * What `merged` emits for an unresolved conflict region:
   *   "base"  (default) — original base text, so a caller can substitute a chosen option
   *                       later (used when surfacing a Conflict object).
   *   "first" — the lowest-side-index option (e.g. the accumulated "ours" content when
   *             applying one op's patch onto current). `clean` is still false.
   */
  onConflict?: "base" | "first";
  /**
   * Pick the winner of a contended region (docs/22 §3.1). Returns an index into
   * `region.options`, or `null` when it cannot decide.
   *
   * A decided region is NOT a conflict: its chosen text goes into `merged` and it is left
   * out of `conflicts`. `null` — or anything that is not a valid option index — falls back
   * to `onConflict` and keeps the region in `conflicts`, so "policy could not decide
   * either" stays a first-class outcome that reaches a human.
   *
   * This module never computes what to pick and never learns why: variant indices are the
   * only thing it hands over. Injecting the choice is what keeps a trust ladder, evidence
   * and code ownership out of a text merger while still letting them decide region
   * content — the same discipline that keeps this file blind to what language it merges.
   */
  arbitrate?: (region: ConflictRegion) => number | null;
}

/**
 * Merge `variants` (each a full file content) over `base`. `variants` MUST already be
 * in the caller's canonical order (e.g. lamport, oid) — the merge is deterministic in
 * that order. Variants identical to base contribute nothing.
 */
export function merge3(base: string, variants: string[], opts: Merge3Opts = {}): Merge3Result {
  const onConflict = opts.onConflict ?? "base";
  // ── Safety fallback: binary or oversized → atomic, never a bogus line merge. ──
  const distinct = [...new Set(variants.filter((v) => v !== base))];
  if (distinct.length === 0) return { clean: true, merged: base, conflicts: [] };
  const unsafe =
    isBinary(base) ||
    distinct.some(isBinary) ||
    splitLines(base).length > MAX_LINES ||
    distinct.some((v) => splitLines(v).length > MAX_LINES);
  if (unsafe) {
    if (distinct.length === 1) return { clean: true, merged: distinct[0]!, conflicts: [], atomic: true };
    // Deliberately NOT arbitrated (docs/22 §3.1): `sides` below index the DISTINCT-content
    // list, not the caller's variant order, so side → op is not recoverable here. An opaque
    // atomic contest stays a conflict for a human.
    return {
      clean: false,
      merged: base,
      atomic: true,
      conflicts: [
        {
          baseStart: 0,
          // Atomic: the whole content is one opaque conflict — line counts are
          // meaningless here (may be binary), so don't pay/trust splitLines.
          baseEnd: 1,
          base,
          mergedStart: 0,
          options: distinct.map((text, i) => ({ sides: [i], text })),
        },
      ],
    };
  }

  const baseLines = splitLines(base);

  // ── Each variant → hunks vs base. Variants equal to base yield none. ──
  const allHunks: Hunk[] = [];
  variants.forEach((v, side) => {
    if (v === base) return;
    for (const h of diffHunks(baseLines, splitLines(v))) allHunks.push({ ...h, side });
  });
  if (allHunks.length === 0) return { clean: true, merged: base, conflicts: [] };

  // Collapse byte-identical hunks (same span + replacement) from different variants:
  // that is agreement, not contention.
  const keyOf = (h: Hunk) => `${h.start}:${h.end}:${joinLines(h.lines)}`;
  const byKey = new Map<string, Hunk & { sides: number[] }>();
  for (const h of allHunks) {
    const k = keyOf(h);
    const cur = byKey.get(k);
    if (cur) cur.sides.push(h.side);
    else byKey.set(k, { ...h, sides: [h.side] });
  }
  const hunks = [...byKey.values()].sort(
    (a, b) => a.start - b.start || a.end - b.end || Math.min(...a.sides) - Math.min(...b.sides),
  );

  // ── Cluster overlapping hunks. Disjoint clusters compose; multi-variant clusters
  //    with >1 distinct replacement are conflicts. ──
  type Cluster = { start: number; end: number; members: (Hunk & { sides: number[] })[] };
  const clusters: Cluster[] = [];
  for (const h of hunks) {
    const last = clusters[clusters.length - 1];
    // Overlap: intervals [s,e) intersect, OR both are insertions at the same position.
    const overlaps =
      last &&
      (h.start < last.end || (h.start === last.end && (h.start === h.end || last.end === last.start)));
    if (overlaps) {
      last!.end = Math.max(last!.end, h.end);
      last!.members.push(h);
    } else {
      clusters.push({ start: h.start, end: h.end, members: [h] });
    }
  }

  // ── Emit merged text, walking base; record conflicts. ──
  const out: string[] = [];
  const conflicts: ConflictRegion[] = [];
  let cursor = 0; // next base line to copy
  for (const cl of clusters) {
    // copy untouched base lines before the cluster
    for (let i = cursor; i < cl.start; i++) out.push(baseLines[i]!);
    cursor = cl.start;

    const sidesInCluster = [...new Set(cl.members.flatMap((m) => m.sides))].sort((a, b) => a - b);
    // Each side's rendering of the cluster's base span [cl.start, cl.end), as LINES.
    // The key must distinguish zero lines from one empty line, so it carries the count —
    // joined text alone cannot ("" is both).
    const renders = new Map<string, { lines: string[]; sides: number[] }>();
    for (const side of sidesInCluster) {
      const lines = renderSpan(baseLines, cl.start, cl.end, cl.members.filter((m) => m.sides.includes(side)));
      const key = `${lines.length}:${joinLines(lines)}`;
      const e = renders.get(key);
      if (e) e.sides.push(side);
      else renders.set(key, { lines, sides: [side] });
    }
    const distinctRenders = [...renders.values()];

    if (distinctRenders.length === 1) {
      // Agreement (or a single contributing variant): apply the change.
      out.push(...distinctRenders[0]!.lines);
    } else {
      // Genuine contention: offer the options and let the caller's arbiter decide. Undecided
      // ⇒ record a conflict and emit either base or the first option.
      const mergedStart = out.length;
      // `ConflictOption.text` stays joined text (public shape), but we keep the lines beside
      // it so an arbitrated deletion emits zero lines instead of one blank one.
      const options = distinctRenders
        .map(({ lines, sides }) => ({ sides: sides.sort((a, b) => a - b), text: joinLines(lines), lines }))
        .sort((a, b) => Math.min(...a.sides) - Math.min(...b.sides));
      const region: ConflictRegion = {
        baseStart: cl.start,
        baseEnd: cl.end,
        base: joinLines(baseLines.slice(cl.start, cl.end)),
        mergedStart,
        options: options.map(({ sides, text }) => ({ sides, text })),
      };
      const pick = opts.arbitrate?.(region) ?? null;
      const decided = pick !== null && Number.isInteger(pick) && pick >= 0 && pick < options.length;
      if (decided) {
        out.push(...options[pick]!.lines);
      } else {
        // Base is already lines — no round trip through text here either.
        const emit = onConflict === "first" ? options[0]!.lines : baseLines.slice(cl.start, cl.end);
        out.push(...emit);
        conflicts.push(region);
      }
    }
    cursor = cl.end;
  }
  for (let i = cursor; i < baseLines.length; i++) out.push(baseLines[i]!);

  return { clean: conflicts.length === 0, merged: joinLines(out), conflicts };
}

/**
 * Render one variant's version of base span [start,end): apply that variant's hunks
 * (already restricted to this cluster) onto base[start:end). Hunks are non-overlapping
 * within a single variant, so a left-to-right splice is exact.
 *
 * Returns LINES, not joined text. A span that a variant deletes entirely renders as zero
 * lines, and `""` cannot say that — `"".split("\n")` is `[""]`, one empty line. Round-tripping
 * through a string turned every pure deletion into "replace with one blank line" (the blank
 * lines then accumulated on every reprojection).
 */
function renderSpan(baseLines: string[], start: number, end: number, members: Hunk[]): string[] {
  const sorted = [...members].sort((a, b) => a.start - b.start);
  const out: string[] = [];
  let cur = start;
  for (const h of sorted) {
    const hs = Math.max(h.start, start);
    for (let i = cur; i < hs; i++) out.push(baseLines[i]!);
    out.push(...h.lines);
    cur = Math.max(cur, Math.min(h.end, end));
  }
  for (let i = cur; i < end; i++) out.push(baseLines[i]!);
  return out;
}

/**
 * How many lines of `a` survive into `b` — the length of their longest common
 * subsequence of lines.
 *
 * Derived from `diffHunks` instead of adding a second algorithm: in that edit script every
 * line of `a` is either matched (producing no hunk) or consumed inside some hunk's
 * `[start, end)` span, so the LCS length is `a.length` minus the total span the hunks
 * cover. Exposed for the capture path's rename similarity (docs/19 §3.1), and as
 * language-blind as the rest of this module — it compares lines and nothing else.
 */
export function lcsLineLength(a: string[], b: string[]): number {
  let consumed = 0;
  for (const h of diffHunks(a, b)) consumed += h.end - h.start;
  return a.length - consumed;
}

/**
 * Line-level diff (LCS) → maximal changed segments. Each Hunk replaces base[start:end)
 * with `lines`. Unchanged lines produce no hunk. Deterministic.
 */
export function diffHunks(a: string[], b: string[]): Omit<Hunk, "side">[] {
  const n = a.length;
  const m = b.length;
  // LCS DP table (lengths). O(n*m) — fine for source files.
  const dp: number[][] = Array.from({ length: n + 1 }, () => new Array<number>(m + 1).fill(0));
  for (let i = n - 1; i >= 0; i--)
    for (let j = m - 1; j >= 0; j--)
      dp[i]![j] = a[i] === b[j] ? dp[i + 1]![j + 1]! + 1 : Math.max(dp[i + 1]![j]!, dp[i]![j + 1]!);

  // Backtrack to an edit script; coalesce consecutive non-matches into hunks.
  const hunks: Omit<Hunk, "side">[] = [];
  let i = 0;
  let j = 0;
  let segStart = -1;
  let repl: string[] = [];
  const flush = (atBase: number) => {
    if (segStart !== -1) {
      hunks.push({ start: segStart, end: atBase, lines: repl });
      segStart = -1;
      repl = [];
    }
  };
  while (i < n && j < m) {
    if (a[i] === b[j]) {
      flush(i);
      i++;
      j++;
    } else if (dp[i + 1]![j]! >= dp[i]![j + 1]!) {
      // delete a[i]
      if (segStart === -1) segStart = i;
      i++;
    } else {
      // insert b[j]
      if (segStart === -1) segStart = i;
      repl.push(b[j]!);
      j++;
    }
  }
  // tail: remaining deletions / insertions
  if (i < n || j < m) {
    if (segStart === -1) segStart = i;
    while (j < m) repl.push(b[j++]!);
    flush(n);
  } else {
    flush(i);
  }
  return hunks;
}
