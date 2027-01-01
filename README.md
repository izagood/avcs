# AVCS — Agentic Version Control System

*An AI-native version control system for humans and AI agents working concurrently.*

[![CI](https://github.com/izagood/avcs/actions/workflows/ci.yml/badge.svg)](https://github.com/izagood/avcs/actions/workflows/ci.yml)
![status](https://img.shields.io/badge/status-experimental-orange)
![rust](https://img.shields.io/badge/rust-%E2%89%A51.88-brightgreen)
![license](https://img.shields.io/badge/license-Apache--2.0-green)

**An agent should not spend its context on version control.** That is the whole design
goal, and it is measured rather than asserted — here is what the same work costs an agent:

| What an agent pays for | git / the full surface | AVCS |
|---|---|---|
| Landing a change after someone else's PR merged first (30 KB module) | **18,922** tokens | **279** tokens — *99% less* |
| Round trips to finish that recovery | 7 | 4 |
| Tool schema, paid on **every** session | ≈8.8k tokens (39 tools) | ≈3.5k tokens (13, `--profile core`) |
| What a same-line collision hands the model | the whole file, with conflict markers | one object naming the two contending operations |

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/rebase-token-cost-dark.svg">
  <img alt="Agent tokens to land a change after another PR merged first: git costs 446, 5,249 and 18,922 tokens on 0.7 KB, 8 KB and 30 KB files, while AVCS stays flat at 279" src="docs/assets/rebase-token-cost-light.svg" width="820">
</picture>

git's recovery cost tracks the size of the **file** — a conflict is bytes inside it, so the
agent reads the whole module and writes the whole module back to change one line. AVCS's
tracks the size of the **change**: a conflict is an object naming the two contending
operations, so it stays flat as the file grows. There is also no branch to rewrite and
nothing to force-push, which is why the round trips differ — and that is *one* cycle,
repeated for every PR that merges ahead of yours. Across the file sizes measured the saving
is 37–99%.

None of this is a compression trick bolted on afterwards. It falls out of storing the
operation graph instead of snapshots: there is no rebase to perform, so there is nothing to
re-read. Method, caveats and the harness that produced the rebase numbers:
[avcs-demo → what it costs an agent in tokens](https://github.com/izagood/avcs-demo#what-it-costs-an-agent-in-tokens).
The schema figures are the advertised MCP surface itself — 35 KB of JSON against 14 KB, at
the usual ≈4 bytes per token.

> Git records **when** the code changed.
> AVCS records **who changed it, with what intent, on what evidence, and through which conflict decisions** the code reached its current state.

AVCS is a new, deliberately Git-incompatible version control system built for a world where humans and **many AI agents edit the same codebase concurrently**. It drops the commit / branch / merge / conflict-marker model and instead stores **intent**, **session**, **operation**, **evidence**, and **decision** as first-class objects. The code tree is not the source of truth — it is a **projection** computed by deterministically *reducing* the operation graph:

```
state = reduce(base, operationDAG, decisions, policy, materializer)
```

The same objects + the same policy + the same materializer produce the same tree on any replica. Merging is not text selection; it is a pure, deterministic reduction.

> **Status:** research prototype. The implementation is real and test-covered, but every phase is built to a *working-MVP depth* (language-neutral text 3-way merge, ed25519 signing). Structure-aware merge, semantic-break detection, multi-signature trust, and hardened distributed sync are tracked on the [roadmap](docs/07-roadmap.md).

**Jump in:** [install](#install) · [your first five minutes](#your-first-five-minutes-no-server-no-git-required) · [work against a server](#work-against-a-server) · [connect an agent over MCP](#connect-agents-mcp) · [agent quickstart walkthrough](docs/25-agent-quickstart.md)

**See it run first:** [`izagood/avcs-demo`](https://github.com/izagood/avcs-demo) — a runnable
demo of the question this design answers: *what happens when two agents edit the same file at
the same time?* One `./demo.sh` walks a stale-head land that is absorbed instead of rejected,
a same-file auto-merge with no rebase, and a same-line collision that becomes a signed
decision rather than conflict markers.

## Why not a layer on top of git?

Every "AI + git" tool eventually stores the agent's context *beside* the history — commit
trailers, PR comments, sidecar JSON. AVCS exists because these objects have to be
**load-bearing** — consumed by the merge machinery itself — and bolted onto git they can't be:

- **Evidence must gate merging.** git happily merges a behavior change with no passing
  test. In AVCS that change is graded **L3 — blocked** by the reducer until *trusted*
  evidence lands, and an operation's own author vouching for it does not count.
- **Decisions must outlive the merge.** `git merge` resolves a conflict by emitting bytes;
  the choice and its rationale evaporate. An AVCS `decision` is a signed object —
  recallable later, and prior decisions bias future auto-resolution.
- **Concurrent edits must not degrade into conflict markers.** Two agents editing one
  file meet a deterministic policy reduction (L0–L4 below), not `<<<<<<<` in the tree
  plus a human holding the pieces.
- **Intent must travel with the work.** A trailer is inert text. An `intent` (goal +
  constraints + allowed scope) is what sessions open against, what leases and contention
  checks are scoped by, and what `avcs.context.build` hands the next agent.

git stores snapshots and leaves the merge to text selection; AVCS stores the operation
graph and makes the merge a computation over intent, evidence, and decisions. That is why
it is deliberately git-**incompatible** — these objects are the engine, not metadata.
(git interop still exists, as a bridge: [docs/14](docs/14-git-bridge.md), [docs/20](docs/20-workspace-bridge.md).)

## Core principles

| # | Principle | Contrast with Git |
|---|-----------|-------------------|
| 1 | **Operations are history**, not commits | A commit is merely a checkpoint over many operations |
| 2 | **Identity is the entity ID**, not the file path | Rename + edit can auto-merge |
| 3 | **Merge is a deterministic reduction**, not text selection | No conflict markers |
| 4 | **A conflict is a first-class `decision` object**, not a broken file | The rationale stays in history |
| 5 | **AI output is a proposed operation with attached evidence**, not trusted code | A behavior change with no test cannot be `accepted` |
| 6 | **Code never defaults to last-write-wins** | Precedence is decided by policy |

## How it works

Every meaningful thing is a content-addressed, append-only object. Code is a *projection* over the operation DAG, never stored as commits.

| Object | Role |
|--------|------|
| `intent` | Why a change is being made (goal + constraints + allowed scope) |
| `session` | An agent/human work episode against an intent |
| `operation` | A single semantic change unit — the real history |
| `evidence` | Machine-checkable proof (test / typecheck / lint / scan) attached to operations |
| `decision` | A recorded resolution of a conflict or design choice |
| `checkpoint` | A verified (ops + policy + materializer) state vector — replaces a commit |
| `view` | A declarative query over the operation graph — replaces a branch |
| `release` | A signed, provenance-bearing checkpoint — replaces a tag |
| `policy` | The deterministic merge rules the reducer is parameterized by |

…plus `blob` for raw content and the governance objects (`lease`, `membership`, `protection`, `promotion`, `redaction`, `override`, `approval`, `line`, `integration`) used by the multi-machine and security phases.

## Conflict resolution levels

AVCS never falls back to last-write-wins for code. Contending operations are graded and resolved with a recorded rationale:

- **L0 / L1** — different entities, or **disjoint line regions** in the same file → **auto-merge**
- **L2** — concurrent edits that overlap the same line region → **policy auto-decision** (human-preferred, trust-weighted); the auto-decision is itself recorded in `autoDecisions`
- **L3** — a behavior change with no *trusted* evidence → **blocked**
- **L4** — a public-API break → **requires a human decision**, routed to the scope's owners

Evidence trust matters: an operation's own author cannot vouch for it. Evidence-gating and the passing-test bonus only count evidence produced by a *non-authoring, trusted* actor (CI bot / human).

## What works today

The reducer and policy engine are the foundation; the higher phases build distributed collaboration, security, and observability on top.

**Foundation (Phases 1–6)**

- **Storage core** — append-only, content-addressed object store (`.avcs/objects`)
- **Deterministic reducer + policy engine** — the L0–L4 conflict grading above, with a priority ladder, bounded reliability nudges, and auditable auto-decisions
- **Language-neutral text merge** (Phase 2) — a deterministic N-way line-level 3-way merge (`crates/avcs-reducer`), so edits to disjoint regions of one file auto-merge regardless of language; overlapping edits become a policy-resolved conflict region. No language parsing in the core
- **Cryptographic trust** (Phase 3) — ed25519-signed evidence/decision; forged signatures fail the trust gate. Real validation runner, `WorkLease`, `RepairContext`
- **Decision memory** (Phase 4) — recallable prior human decisions (`recallDecisions`) and distilled "learned policies" that bias future auto-resolution
- **Policy depth** (Phase 5) — code-owner routing and bounded reliability learning
- **Release & provenance** (Phase 6) — verified checkpoints + CycloneDX SBOM + signed artifacts

**Collaboration, scale & security (Phases 7–12)**

- **Phase 7 — multi-machine:** membership/roles (signed key federation), `pull` (object gossip; two replicas converge to the same `treeHash`), protection + `finalize` CAS (non-fast-forward rejected, so a stale push can't overwrite fresh history)
- **Phase 8 — lineage:** long-lived divergent lines (e.g. v1.x ∥ v2.x, same path, different content, zero conflict), `portOp` (backport = cherry-pick)
- **Phase 9 — scale:** entity index, `materializeAt` (time travel), chunked large-blob storage with dedup
- **Phase 10 — observability:** `blame` (who/why), `logP`, deterministic `bisect`, `diff`
- **Phase 11 — external contributions:** quarantine tier + `promote` + untrusted-CI gate
- **Phase 12 — security:** `redact` (byte-eviction of leaked secrets, oid preserved), break-glass `override`, forward-only rollback
- **Local undo** ([docs/23](docs/23-local-undo.md)) — `avcs undo [--last | <op-oid>…] [--purge] [--no-git]`: drop local ops from the view, and with `--purge` evict the bytes they uniquely reference. Refuses once the ops have been pushed, because that case belongs to admin-gated `redact`. In a git-bridged repo `--purge` clears the **git** copy too — but only where it can prove the rewrite is safe and local (nothing on a remote, the commits at the tip, no other work in them, a clean tree); anywhere else it still does the AVCS side and names precisely what is left and the one command that fits, up to and including "rotate the credential, it is already published"
- **The working tree is genuinely derived** — `checkout` records what it projected
  (`.avcs/projection.json`, path → blob oid) and, on the next projection, removes the files
  the target view no longer contains. Files it never wrote — build output, ignored files,
  anything you just created — are untouched, and a projected file you have since edited is
  kept and named in a notice rather than silently overwritten. Switching views therefore
  yields *that view*, not the union of every view projected before it

Branches become **views**, commits become **checkpoints**, tags become **releases**. Agents drive AVCS through a first-class **MCP server** (39 tools, or 13 with `--profile core`); humans use the **CLI**. Since Phase 14 the server runs an **integration queue** (`avcs submit`, `POST /integrate`): a stale submission is never told "head moved — pull first" — the server re-reduces the frontier union on the submitter's behalf, and the outcome is always a verdict (`advanced` | `conflict` repair packet | `needs_evidence` — one validation run, never a redo | `queued`). Since Phase 15 replicas converge **live** (`GET /events` long-poll, `avcs sync --watch`, contention early-warning), and Phase 16 completed the MCP surface: `avcs.sync.land` lands work in one call, `avcs.context.build` assembles bounded working context with deterministic truncation, and subscribable resources notify a client when the head moves — see [docs/17](docs/17-sync-convergence.md) and [docs/18](docs/18-mcp-first-class.md). The behavior is pinned by an 827-test contract suite (`test/*.test.ts`, all green) and `tsc` is clean.

## Install

AVCS is one executable without dependencies. The installer downloads it from the latest [GitHub Release](https://github.com/izagood/avcs/releases), checks it against the release's `SHA256SUMS`, and puts it into `~/.local/bin`:

```bash
curl -fsSL https://raw.githubusercontent.com/izagood/avcs/main/install.sh | bash
avcs version
```

If a download or its checksum fails, nothing is installed and an `avcs` you already have stays as it is. To upgrade, run it again.

| System | Archive in the release |
|---|---|
| macOS 11 or newer, Apple silicon | `avcs-aarch64-apple-darwin.tar.gz` |
| Linux x86_64, glibc 2.28 or newer | `avcs-x86_64-unknown-linux-gnu.tar.gz` |
| Linux arm64, glibc 2.28 or newer | `avcs-aarch64-unknown-linux-gnu.tar.gz` |

Options go after `bash -s --`:

```bash
curl -fsSL https://raw.githubusercontent.com/izagood/avcs/main/install.sh | bash -s -- --version 0.52.0
#   --version <version>    a certain release (or AVCS_VERSION)
#   --bin-dir <dir>        another directory (or AVCS_BIN_DIR)
#   --name <cmd>           another command name
```

To uninstall, delete the executable, or run `./uninstall.sh` from a checkout. Your repos and keys stay.

**Coming from an earlier install?** The same command replaces the launcher that ran AVCS from a checkout with Node. `--ref` and `--dir` are gone. The old checkout in `~/.local/share/avcs` is no longer used, and you can delete it.

**On another system**, build it from source with Rust 1.88 or newer:

```bash
git clone https://github.com/izagood/avcs.git && cd avcs
cargo build --release --locked -p avcs-cli    # the executable is target/release/avcs
```

### Your first five minutes (no server, no git required)

AVCS is local-first: a repo on your disk is a complete VCS — history, blame, undo,
releases — with no server and no git anywhere. In an existing project directory:

```bash
avcs init .                        # create the repo (inside a git repo is fine — .avcs is git-ignored)
avcs import . -m "initial import"  # bring the existing tree in as operations

# …edit files as usual, then record the change:
avcs commit -m "add mul()"         # authors operations for your working-tree changes

avcs status                        # operation / conflict summary
avcs log                           # operation history
avcs blame file:src/math.js        # who owns this file and why (entity key = file:<path>)
avcs conflicts                     # decisions a human still owes
avcs decide <conflict-id> --choose <op-oid> --reason "…"   # …and pay one: a signed decision


avcs undo --last                   # take the last operation back out of the view…
avcs checkout                      # …and re-project the working tree from it
```

Two things to notice: `commit` is not a git commit — it authors semantic *operations*,
the real history; and the working tree is a *projection* you re-materialize with
`checkout`, not the source of truth. `avcs help` lists every command.

### Signing identity

An avcs identity belongs to you and this machine, not to one checkout — the same scope as
`~/.ssh` or `~/.gnupg`. Provision it once and every repo on the box can sign with it:

```bash
avcs key provision human:you    # writes ~/.avcs/private/human:you.json (0600, dir 0700)
avcs key ls                     # who this machine can sign as, and which keystore each came from
avcs key import <key-file>      # put an existing identity on a NEW machine
```

The keystore is `$AVCS_CONFIG_HOME`, else `$XDG_CONFIG_HOME/avcs`, else `~/.avcs`. A repo may
keep its own key in `<store>/private/` to sign as a *different* actor (a CI checkout, a second
identity); that override is read first. See [12 — Local production](docs/12-local-production.md#개인키-보관소-machine-level-keystore).

Your **id** is your identity — trust, keys and governance key on it. For attribution and
contact, set a display name and email the git way; they ride in every operation you author
(so blame and history can show and reach you) but never gate anything:

```bash
avcs config user.name  "Ada Lovelace"
avcs config user.email "ada@example.com"
avcs config actor      "human:ada"      # the id commits author as (else your sole key / AVCS_ACTOR)
avcs config                              # show what is set
avcs config auto-key   off               # do not make a key where there is none
```

On a computer without a signing key, the first command that writes makes one and tells you so. It is
called `agent:` and the first 8 digits of the key's fingerprint, and lives with your other keys in
`~/.avcs/private`. If a computer has several keys and none of them was made like that, choose one with
`avcs config actor`: until then a repo without members takes the work unsigned and says so, and one
with members does not take it. `git commit` goes on in any case, unless a conflict is open.

The tools of `avcs mcp` do the same. An agent that gives a name without a key here writes with the key
that was made like that, and its own name is kept as the one that is shown. The tools do not sign
operations, evidence, approvals or landings for a person. If the keys cannot be read, a repo without
members takes the work unsigned and says so. Agents that share a key still count as different ones in leases and contention
warnings, if they work in different conversations or gave different names.

What a person has to stand for (`decide`, `approve` and what changes the rules) is never signed with a
key that was made like that, unless you name it with `--as`, `AVCS_ACTOR` or `avcs config actor`.

These live in `.avcs/config.json`; `AVCS_AUTHOR_NAME` / `AVCS_AUTHOR_EMAIL` / `AVCS_ACTOR` /
`AVCS_AUTO_KEY` override per invocation.

### Work against a server

A repo stays useful with no server at all. Once there is one —
[avcs-server](#run-a-server-avcs-server), or any conforming implementation — the whole exchange
is a handful of commands:

```bash
avcs clone https://your.server/acme/web .      # fetch the graph AND project a working tree
avcs clone https://your.server/acme/web . --at <checkpoint>   # …at one exact checkpoint
avcs sync                                      # pull + push against the remote it recorded
avcs sync --watch                              # live convergence: long-poll + contention early warning
avcs land -m "add mul()"                       # push + checkpoint + integrate, in one step
```

`land` is the one to reach for. A stale head is absorbed by the server's integration queue
rather than bounced back as "head moved — pull first", so the outcome is `landed` or a
conflict packet for a human to decide — never a redo. `avcs remote add <name> <url>`
registers additional servers; `avcs sync <name>` picks one.

**Reading from CI, without handing out a signing key.** The default credential is an
`AVCS-Sig` signature over the canonical request, which covers the method and the body — a
captured read credential cannot be replayed as a write. That is the right default, and a
poor fit for an ephemeral reader. So a *read* also accepts a bearer token:

```bash
export AVCS_HUB_TOKEN=…
export AVCS_HUB_TOKEN_ORIGIN=https://your.server   # the server the token is for
avcs clone https://your.server/acme/web .
```

Set `AVCS_HUB_TOKEN_ORIGIN` wherever you set the token, to the address of the server that issued it:
avcs sends the token to that server only. **Without it the token is not sent to any server.**
It is `https://host` or `https://host:port`, with nothing after it. For any other server, or if it is
not set, avcs goes on as if there were no token and says so: it signs if there is a key, and otherwise
reads what the server lets everybody read. A value that it cannot read stops the command before
anything is sent. It is read from the environment only, never from a repo.

What a server says, for example why it refused something or which file a conflict is about, is shown in
quotes after `the hub sent this text:`. It is not advice of avcs, and no command that avcs recommends has
any of it. A text about `AVCS_HUB_TOKEN` is not shown: take the address for
`AVCS_HUB_TOKEN_ORIGIN` from whoever gave you the token.

avcs sends the token only when it reads; what writes is always signed. What the token itself may do is
up to the server that issued it, so use one that can only read: on avcshub, one made with
`maxRole: reader`. A signing key that
you made or imported wins over the token, so a signed reader is never silently downgraded. One that
avcs made by itself does not, as the server may not know it: with a token it only signs what writes,
and a read for which the server answers the token with `401`. If the server takes that signature, the
same command signs what it reads after that at once.

avcs does not follow redirects. If a server points to another address, the command stops and shows
which server that is; if it is the right one, use that address instead.
The token's format, lifetime and scope belong to the server — see [docs/26](docs/26-hub-protocol.md).

### Run a server (avcs-server)

[avcs-server](https://github.com/izagood/avcs-server) hosts many repos, each at `/<org>/<repo>`. Its
Rust version always needs a **root key**: a repo's members are those the root key signed, and
only members may write. **Reading is open by default**: whoever reaches the server can read every repo on
it, without a login. For private repos, start it with `AVCS_SERVER_READ=members` (step 3).

**1. Install `avcs` and build the server.** Install `avcs` 0.52.0 or newer with
[`install.sh`](#install); older versions have no `root` and `member` commands, and this server does not
take what they commit. `avcs version` shows yours. Building the server takes Rust 1.89 or newer:

```bash
cargo install --locked --git https://github.com/izagood/avcs-server avcs-server
```

It goes to `~/.cargo/bin`.

**2. Make a repo, the root key and the first member**, in the directory of your project:

```bash
avcs init .
avcs root new ../root.pem                  # the private key; ../root.pem.pub is the public one
avcs root add ../root.pem.pub              # trust it for this repo, on this machine
avcs key provision human:you
avcs config actor human:you
avcs member add human:you --role admin --root-key ../root.pem
```

Keep `root.pem` out of the repo and off the server, and have a copy: without it nobody can be made
a member or revoked. The server takes only operations that a member signed, so start with a new repo
and not with one that has unsigned history.

**3. Start the server** with the *public* key, in another terminal:

```bash
AVCS_SERVER_ROOT_KEYS=../root.pem.pub AVCS_SERVER_DATA=../avcs-data avcs-server
# avcs-server listening at http://127.0.0.1:8420  (data: ../avcs-data)
```

Unless you set `HOST`, it listens on this machine only. For others to reach it, put a reverse proxy in
front. Everybody who reaches it can then read your repos, so if they are private, start the server like
this **before** you add the proxy:

```bash
AVCS_SERVER_READ=members AVCS_SERVER_ROOT_KEYS=../root.pem.pub AVCS_SERVER_DATA=../avcs-data avcs-server
```

Its [README](https://github.com/izagood/avcs-server/blob/main/crates/avcs-server/README.md) has the proxy
and all other settings.

**4. Send the membership as the root.** The first write to a new repo has to be signed with the root
key. `avcs key import` reads JSON, so this needs [`jq`](https://jqlang.org). The key goes to a
directory of its own, which you delete afterwards:

```bash
(umask 077; mkdir ../root-home; jq -Rs '{privateKey: .}' ../root.pem > ../root-home/key.json)
AVCS_CONFIG_HOME=../root-home avcs key import ../root-home/key.json --as human:root
AVCS_CONFIG_HOME=../root-home avcs push http://127.0.0.1:8420/acme/web --as human:root
rm -r ../root-home
```

Delete `../root-home` even if the push fails: the private key is in it. Then do the step again.

**5. Work with it** under your own name:

```bash
avcs remote add origin http://127.0.0.1:8420/acme/web
avcs commit -m "first"
avcs land -m "first"
```

**To add somebody**, have them clone the repo, run `avcs key provision human:them` and send you what
`avcs key show human:them` prints. Then:

```bash
avcs member add human:them --role maintainer --root-key ../root.pem --public-key them.pub
```

This prints the fingerprint of the key. Before you send it to the server, compare it with them some other
way than the one the key came by, such as on the phone: if somebody swapped the key, that person would
become the maintainer. They see theirs with this command (if it prints a `=`, the
fingerprint is what comes after it):

```bash
avcs key show human:them | grep -v -e ----- | openssl base64 -d | openssl dgst -sha256
```

If it is the same, run `avcs sync`. If not, run `avcs member revoke human:them --root-key ../root.pem`
first, and ask for the key again.

They need `root.pem.pub` from you: `clone` writes no files until they have run
`avcs root add root.pem.pub` and `avcs checkout` in the clone. `root add` prints a fingerprint too, which
they compare with the one that `avcs root new` showed you (`avcs root ls` shows it again).

With `AVCS_SERVER_READ=members` they cannot clone before they are a member (401). They then make the key
in a new directory, with `avcs init .` and `avcs key provision human:them`, and clone into another
directory once you have run `avcs sync`.

### Connect agents (MCP)

Agents drive AVCS through its MCP server. Once `avcs` is installed, register the server with the Claude Code CLI:

```bash
avcs mcp install            # runs `claude mcp add avcs -- avcs mcp` for you (scope: user)
claude mcp list             # confirm "avcs" is Connected
```

`avcs mcp` itself is the stdio server agents spawn (target repo = `$AVCS_REPO`, else the cwd). To register by hand — or for any other MCP client — point it at `avcs mcp`:

```bash
claude mcp add avcs -- avcs mcp
```

Every tool answers compactly by default — pretty-printing is an opt-in `verbose` flag on the
call, because whitespace an agent never reads is still whitespace it pays for.

**The loop an agent runs** — five moves, and landing is one call:

```
avcs.guide                                  # the loop, the rules, error recovery
avcs.context.build   { intentOid }          # provenance, prior decisions, live risks
avcs.operation.propose { path, content }    # never write final files directly
avcs.validate.run + avcs.evidence.attach    # a behaviour change needs passing evidence
avcs.sync.land       { by }                 # push + checkpoint + integrate → landed | conflict
```

`sync.land` is the point: a stale head is absorbed for you, so the outcome is either `landed` or a conflict packet for a human — never "pull and redo". Add `--profile core` to advertise only these 13 tools instead of all 39 — the schema an agent is handed drops from 35 KB to 14 KB, on every session:

```bash
claude mcp add avcs -- avcs mcp --profile core
```

## Use as a library

The crates in [`crates/`](crates/README.md) are what the `avcs` executable is made of. They are not on
crates.io, so depend on a commit of this repository, as
[avcs-server](https://github.com/izagood/avcs-server) does:

```toml
avcs-repo = { git = "https://github.com/izagood/avcs", rev = "<commit>" }
```

The TypeScript library `@izagood/avcs` is not developed any more. Its last commit in this repository is
[`5bb716d9`](https://github.com/izagood/avcs/tree/5bb716d90e62aea5aa381d99956a40252ac8940a).

## Build your own server

AVCS is a protocol, not a service. **A conforming server needs three endpoints:**

```
GET  /have            the oids you hold        → ["operation_ab12…", …]
GET  /objects/:oid    one object as JSON       → { … }  (404 if absent)
POST /objects         take one object          → { "oid": "operation_ab12…" }
```

Everything else is optional. The client reads capability flags from `GET /version`, and when a
flag is absent — or an endpoint answers `404`/`405`/`501` — it falls back on its own. A
read-only mirror serving only the first two is a legitimate server; so is one without the
integration queue, without batching, without long-poll.

That is deliberate: avcs is a public client against deployments it does not control.

Two documents are the contract:

- **[26 — Server protocol](docs/26-hub-protocol.md)** — every endpoint's request/response shape,
  status codes, capability negotiation, the SSH-style request signature, and a table of the
  mistakes server authors actually make.
- **[24 — Canonical interop](docs/24-canonical-interop.md)** — how an oid is computed. Read
  this first if you are not writing JavaScript: an object's identity is the sha256 of its
  canonical JSON, and three parts of that canonicalization are easy to get subtly wrong.
  Diverge and you do not get an error — you get two honest implementations that never
  converge.

Validate your canonicalizer against [`spec/canonical-vectors.json`](spec/canonical-vectors.json)
(10 accepted, 4 rejected, each with the expected canonical bytes and oid) before anything else.

Then point the conformance suite at your server. It runs from a checkout of this repository, needs Node
22.6 or newer, and fetches the reference implementation once:

```bash
npm run reference
AVCS_CONFORMANCE_URL=https://your.hub/acme/web npm run conformance
```

Or let the suite start your server binary itself (it runs `<bin> serve <dir> --port <port>`;
override the argument shape with `AVCS_CONFORMANCE_BIN_ARGS`, using `{dir}` and `{port}`):

```bash
AVCS_CONFORMANCE_BIN=/path/to/your-avcs npm run conformance
```

It reports which levels apply — `core` (the three endpoints, and a clone that reproduces the
source treeHash), then `sync`, `governance`, `queue` as your capability flags allow. A level
you do not advertise is **skipped, not failed**: a partial server is a legitimate one.

What `core` checks is **object replication and clone-ability**, not server-side projection.
The treeHash comparison runs between two *clients* — one that pushed, one that cloned — so it
establishes that your server returned faithfully what it was given, not that your server can
itself derive a tree from those objects. A server that stores and serves objects correctly but
never materializes anything passes `core`, and that is intended: projection is a client
concern, and a server that does it too is doing more than the level asks.

Three implementations to start from:

- **[`examples/server.py`](examples/server.py)** — a complete conforming core-level server in
  one stdlib-only Python file. No JS, no avcs library: its only dependencies are
  [docs/24](docs/24-canonical-interop.md) and the golden vectors, which is the point — run
  `python3 examples/server.py --selftest` to see the vectors check its canonicalizer, then
  point the conformance suite at it.

- **[avcs-server](https://github.com/izagood/avcs-server)** — a standalone, self-hostable,
  multi-repo server on the crates of this repository. Conformance-verified at every level;
  [run it](#run-a-server-avcs-server), read it, or fork it as the starting point for your own deployment.
- **[`startHub`](https://github.com/izagood/avcs/blob/5bb716d90e62aea5aa381d99956a40252ac8940a/src/hub/hubServer.ts)** —
  the TypeScript reference: single-repo, no multi-tenancy, but it serves the whole protocol. It is no
  longer developed. Read it as the spec's executable form.

## Running from a checkout

```bash
cargo build --locked -p avcs-cli    # the executable is target/debug/avcs
cargo test --workspace --locked

npm run reference     # fetches the TypeScript reference implementation into reference/, once
npm run cross         # compares the Rust one with it
npm run conformance   # the conformance suite, on the reference server
npm test              # install.sh and the protocol document
```

The `npm` commands need Node 22.6 or newer, and only the tests use it.

## Code map

What each crate does is in [`crates/README.md`](crates/README.md).

## Design docs

They were written while AVCS was in TypeScript. Paths such as `src/…`, `bench/…` and `test/….test.ts` in them
mean the files of [its last commit](https://github.com/izagood/avcs/tree/5bb716d90e62aea5aa381d99956a40252ac8940a).

- [00 — Overview & principles](docs/00-overview.md)
- [01 — Architecture](docs/01-architecture.md)
- [02 — Object model](docs/02-object-model.md)
- [03 — Reducer & conflict levels](docs/03-reducer.md)
- [04 — Policy engine](docs/04-policy.md)
- [05 — Views · Checkpoints · Releases](docs/05-views-checkpoints.md)
- [06 — MCP / Skill interface](docs/06-mcp-interface.md)
- [07 — Roadmap](docs/07-roadmap.md)
- [08 — Governance & consensus (avcshub)](docs/08-governance.md)
- [09 — Git/GitHub use-case coverage & design evolution](docs/09-usecase-coverage.md)
- [10 — Production design plan](docs/10-production-plan.md)
- [11 — Incremental reduce](docs/11-incremental-reduce.md)
- [12 — Local production](docs/12-local-production.md)
- [13 — Hub production](docs/13-hub-production.md)
- [14 — Git bridge (real-world compatibility)](docs/14-git-bridge.md)
- [15 — Language-neutral core](docs/15-language-neutral-core.md)
- [16 — Workspace scope](docs/16-workspace-scope.md)
- [17 — Sync convergence: integration queue & live sync (design)](docs/17-sync-convergence.md)
- [18 — MCP as the first-class connection](docs/18-mcp-first-class.md)
- [19 — Entity identity: rename × edit commutativity](docs/19-entity-identity.md)
- [20 — Workspace-first git bridge](docs/20-workspace-bridge.md)
- [21 — shared-paths: build environments shared across workspaces](docs/21-shared-paths.md)
- [22 — Region policy arbitration (design)](docs/22-region-arbitration.md)
- [23 — Local undo: the pre-share escape hatch](docs/23-local-undo.md)
- [24 — Canonical interop: the language-neutral canonicalization subset](docs/24-canonical-interop.md)
- [25 — Agent quickstart: driving AVCS from Claude Code (MCP)](docs/25-agent-quickstart.md)
- [26 — Server protocol: what a conforming server must serve](docs/26-hub-protocol.md)

## Contributing

This is an early-stage research prototype and the design is still moving. Issues and discussion are welcome — if you're proposing a change, the design docs above are the best starting point for the rationale behind the current model. Please run `cargo fmt --all --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings` and `cargo test --workspace --locked` before opening a pull request.

### Filing an issue

Hit something you'd like changed while using AVCS? Please open an issue rather than sending free-form feedback — structured reports are far easier to act on. Two templates are provided under [`.github/ISSUE_TEMPLATE`](.github/ISSUE_TEMPLATE):

- **🔧 Change request** — propose a change to existing behavior, the CLI/MCP interface, defaults, or docs.
- **🐞 Bug report** — something behaves incorrectly, crashes, or produces a non-deterministic result.

> 🌐 **Any language is welcome.** File your issue in whatever language you're most comfortable with — English, 한국어, 日本語, etc. Maintainers will translate as needed; don't let language be a barrier to reporting.

Every pull request to `main` runs CI ([`.github/workflows/ci.yml`](.github/workflows/ci.yml)): the Rust checks and tests, the comparison with the reference implementation, and the conformance suite. PRs are merged only when CI is green.

## License

Licensed under the [Apache License 2.0](LICENSE). Copyright © 2026 jaebin lee. See [NOTICE](NOTICE) for attribution.
