# 14 — Git 브릿지 (현실 호환)

AVCS는 의도적으로 Git-비호환이지만, **현실의 개발자는 결국 `git add` → `git commit` → `git push`** 한다. 이 문서는 AVCS로 개발하고 그 **최종 투영(projection)** 을 git에 올리는 다리(bridge)를 설명한다.

핵심 통찰: AVCS에서 코드 트리는 저장되는 것이 아니라 operation DAG를 `reduce()`해서 만든 **파생물**이다. 그래서 `checkout`은 "이 파일들을 쓴다"가 아니라 **"워킹트리를 이 뷰로 만든다"**여야 한다 — 뷰에 없는 파일은 지운다. 무엇을 지울지는 **지난 투영 기록**(`.avcs/projection.json`: 경로 → blob oid)으로 판단하고, 그 기록에 없는 것은 손대지 않는다.

git의 인덱스와 같은 역할이고 규칙도 같다:

| 파일 | 동작 |
|---|---|
| 지난 투영에 있고 대상 뷰에 없음 | **삭제** |
| 투영한 적 없음 (`node_modules`, ignore 대상, 사용자가 새로 만든 파일) | 보존 |
| 지난 투영에 있으나 **바이트가 달라짐** | 보존 + 보고 |

세 번째가 중요하다. 아직 캡처되지 않은 편집은 **작업물**이므로, 투영을 정확하게 만들려고 그것을 지우면 낡은 파일 하나를 없애는 대가로 작업을 잃는다. 그래서 blob oid까지 기록한다 — 없으면 "내가 쓴 그대로"와 "사용자가 고쳤다"를 구분할 수 없다.

`materialize --out <dir>` / `workspace project` 는 **내보내기**라 이 규칙에서 빠진다: 남의 디렉터리를 지우지 않고, 제자리 투영 기록도 건드리지 않는다.

그 파생물은 AVCS가 언제든 결정론적으로 재생성할 수 있으므로, git이 추적할 "실제 코드"는 AVCS가 언제든 결정론적으로 재생성할 수 있다. git은 깨끗한 projection을, AVCS(`.avcs/`)는 풍부한 의도·결정 히스토리를 담당한다.

## 두 가지 모드

도입 장벽이 전혀 다른 두 현실을 모두 지원한다. 모드는 `.avcs/config.json`의 `gitMode`에 저장되고, `.avcs/.gitignore` 내용으로 강제된다.

| | **sidecar** (기본) | **committed** |
|---|---|---|
| 도입 결정 | 개발자 1명, 결재 불필요 | 팀 합의 필요 |
| git이 보는 것 | 깨끗한 projection **만** | projection + `.avcs/objects`·`refs` |
| `.avcs/` | 전부 git-ignore (`*`) | objects·refs·HEAD·config 추적, 캐시만 ignore |
| 히스토리 공유 | 로컬 / hub(Phase 7) | `git push`로 동행 |

```bash
avcs init .                    # sidecar (기본)
avcs init . --mode committed   # committed
avcs git-mode                  # 현재 모드 표시
avcs git-mode committed        # 전환 (.gitignore/.gitattributes 재작성)
```

- **sidecar**: `.avcs/.gitignore`가 `*` 한 줄이라 `.avcs/`는 git에 아무것도 기여하지 않는다. 팀의 git 히스토리는 완전히 그대로다.
- **committed**: 캐시(`indexes/`, `snapshot/`, `oplog`, `objlog`, locks, packs)와 로컬 상태(`.git-pending`)만 무시하고 객체/refs는 추적한다. `objects/`는 불변·content-addressed라 파일명이 겹치지 않아 git이 union으로 안전하게 머지한다(`.avcs/.gitattributes`가 diff/merge 경로에서 제외).

## 워크플로우

### 자동 (권장) — git 훅

`avcs init`은 그 디렉터리가 git 워킹트리의 **루트일 때만** 훅 5종을 자동 설치한다(`--no-hooks`로 생략, 나중에 `avcs install-hooks`). 그러면 **평소처럼 git만 써도** AVCS가 따라온다:

```bash
# 파일 편집 (사람이든 에이전트든)
git add -A
git commit -m "feat: ..."   # 훅이 알아서:
                            #  pre-commit       : 편집을 op으로 캡처 → 충돌 게이트 → checkpoint → 재투영 → re-stage
                            #  prepare-commit-msg: AVCS-Checkpoint/TreeHash/Intent 트레일러 주입
                            #  post-commit      : git SHA ↔ checkpoint back-link 기록
git push

git pull                    # post-merge: reindex(op-log 재구축) + 재투영 → 결정론적 수렴

git worktree add ../feat -b feat   # post-checkout: 새 working tree를 메인 스토어에 attach
```

- pre-commit의 re-stage는 **인덱스가 고른 범위 안에서만** 일어난다(#149). `git add <path>`로 일부만
  올렸다면 그 커밋에는 그 경로만 들어간다 — 스테이징하지 않은 편집은 워킹트리에 그대로 남는다.
  브리지는 정규 내용을 커밋에 반영할 뿐, 커밋의 범위를 넓히지 않는다. 캡처는 별개다: 스토어에는
  워킹트리 전체가 op으로 들어가므로, 커밋에 없는 편집도 감사 이력에서는 누락되지 않는다.
- 열린(needs-human) 충돌이 있으면 pre-commit이 커밋을 **중단**한다. `avcs conflicts`로 선택지를 보고 `avcs decide <conflict-id> --choose <op-oid>`로 결정을 기록한 뒤 다시 커밋.
- `git commit --no-verify`는 훅을 건너뛴다(그 경우 AVCS 캡처가 누락됨 — 피할 것).
- 하위 디렉터리에서 `avcs init` 하면 훅을 설치하지 **않는다**(#133). 훅은 위로 올라가 바깥 레포의 `.git/hooks`에 붙는데 스토어는 아래에 있어, 그 레포의 모든 커밋이 스토어를 못 찾고 죽기 때문이다. 이미 그렇게 설치된 훅을 위해 훅 쪽도 완화했다 — 스토어를 못 찾으면 타임아웃과 똑같이 **fail open**(경고 후 커밋 통과). 충돌 게이트 등 다른 거부는 그대로 커밋을 막는다.

### 수동 — 포slin 명령

훅 없이 명시적으로:

```bash
avcs git-sync -m "feat: ..."            # 캡처 → 게이트 → checkpoint → 재투영 → git add (커밋 직전까지)
avcs git-sync -m "feat: ..." --commit   # 위 + 트레일러 달아 git commit + back-link 기록
git push
```

## 브랜치 → 스코프 매핑

토픽 브랜치는 **수렴할 작업**이다. 그래서 avcs **workspace**로 매핑된다 — 영구 발산 스코프인
line이 아니다([16](16-workspace-scope.md) §4.1, [20](20-workspace-bridge.md)).

| 현재 브랜치 | 스코프 | 뜻 |
|---|---|---|
| trunk | (없음) | base view에 바로 캡처. 태그 없는 op |
| 그 외 브랜치 | `workspace: <브랜치>` | 격리 캡처. base view에서 **안 보임**, land 시 합류 |
| detached HEAD / git 없음 | (없음) | base view |
| `--line <name>` 명시 | `line: <name>` | 사람이 의도한 발산(릴리스 분기 등) |
| 이미 `line:<브랜치>` ref가 있는 브랜치 | `line: <브랜치>` | 이 매핑 이전에 시작한 작업 보호 |

마지막 행이 하위호환의 핵심이다. 브랜치 이름과 같은 line이 **이미 있으면** 그 브랜치는 계속
line으로 캡처된다 — 진행 중인 작업이 축적해 온 view를 잃지 않는다. 마이그레이션은 없다.

### trunk

base view를 나르는 브랜치는 `.avcs/config.json`의 `trunk` 필드로 정한다.

```bash
avcs trunk            # 현재 trunk 표시
avcs trunk dev        # trunk 설정
```

**미설정이면 `main`과 `master` 둘 다 trunk로 본다** — `trunk`가 생기기 전 브리지가 특수 처리했던
정확히 그 쌍이다. 그래서 설정하지 않은 저장소(그리고 `master` 기본 저장소)의 동작은 종전과
완전히 같다. 설정하면 그 이름 하나만 trunk이고, `main`이라도 trunk가 아니면 그냥 토픽
workspace로 취급된다.

### `git merge` = `avcs workspace land`

trunk에서의 머지가 **병합된 브랜치의 workspace를 land**한다. `post-merge` 훅이 그 접합점이다:

```
git merge topic-a        →  post-merge: reindex
                                      → landWorkspace("topic-a")   ← 여기서 수렴이 기록된다
                                      → 캡처 + 재투영
```

land는 캡처 **앞에** 일어난다. land 후에는 그 op들이 base view에 있으므로 머지된 내용이 이미
투영되고 캡처는 다시 만들 것이 없다. 순서를 뒤집으면 같은 내용이 태그 없는 base op으로 한 번 더
기록된다.

병합 브랜치는 git 자신의 reflog(`merge <branch>: …`)로 판정한다. `post-merge`는 인자를 받지
못하고 `MERGE_HEAD`는 그 시점에 이미 사라졌기 때문이다. 다음 중 하나라도 걸리면 **아무것도
land하지 않고** 그 사실을 말한다:

- reflog에 단일 병합 브랜치가 없다(octopus 머지, squash 머지, rebase …)
- 그 이름이 trunk다
- 그 이름이 avcs line이다 (line 머지는 land가 아니라 port다)
- 그 이름으로 태그된 op이 하나도 없다

`landWorkspace`는 추가 전용이라 되돌릴 수 없다. 틀린 workspace를 land하면 남의 미완성 op이
base에 들어가고 취소할 방법이 없으므로, **land하지 않는 것이 언제나 덜 나쁘다.** 훅은 조용히
넘어가지 않고 `avcs workspace land <workspace>` 수동 경로를 안내한다.

```bash
avcs workspace list                  # 이 저장소의 workspace 전부 (landed / in flight)
avcs workspace land topic-a          # 수동 확정
avcs workspace project topic-a --out ../build-a   # 격리 물리 투영 (trunk view + 그 workspace)
```

## Provenance (왜 이 git 커밋을 믿는가)

양방향 링크로 "이 git 커밋의 코드가 정말 그 AVCS 상태의 투영인가"를 검증한다.

- **git → avcs**: 커밋 메시지 트레일러
  ```
  AVCS-Checkpoint: checkpoint_…
  AVCS-TreeHash:   …
  AVCS-Intent:     intent_…
  ```
  (`config.json`의 `trailer: false`로 끌 수 있음. AVCS 모르는 팀원에겐 무해한 주석.)
- **avcs → git**: `git:<sha>` ref가 checkpoint를 가리킴 (post-commit / `--commit`이 기록).

토픽 브랜치에서의 커밋은 그 **workspace의 투영**을 담으므로, checkpoint도 workspace 스코프로
찍힌다(`checkpoint.workspace`). 그래야 트레일러의 treeHash가 git이 실제로 들고 있는 트리를
가리키고 `verify-git`이 의미를 갖는다. 그런 checkpoint로는 보호된 head를 finalize할 수 없다 —
land되지 않은 op을 담고 있으므로 `finalize`가 거부한다.

```bash
avcs verify-git              # HEAD가 링크된 checkpoint의 충실한 투영인지 검사
avcs verify-git <commit>     # 특정 커밋 검사
```

`verify-git`은 checkpoint를 재투영한 내용과 git 트리의 내용을 **파일 단위로 비교**한다(committed 모드에선 `.avcs/` 경로 제외). 한 글자라도 다르면 실패한다.

## 협업 (committed 모드)

협업자는 `.avcs/objects`를 git으로 주고받는다. git merge는 op 그래프의 **union**(거의 무충돌)이고, 진짜 merge는 AVCS `reduce()`다.

- `git pull` 후 객체 파일은 디스크에 도착하지만, **git-ignore된 op-log는 갱신되지 않는다**. `materialize`는 op 집합을 op-log에서 읽으므로, 그대로 두면 새 op을 놓친다. 그래서 `post-merge` 훅이 `avcs reindex`로 op-log를 재구축한 뒤 재투영한다. clone 직후엔 `avcs reindex && avcs checkout`.
- 두 replica가 같은 객체 집합을 가지면 같은 `treeHash`로 수렴한다(결정론).
- **refs 충돌**: 가변 ref(view/checkpoint head)는 git에서 텍스트 충돌할 수 있다. 현재는 수동 해결(union/latest 선택) 후 `avcs reindex`. 전용 merge driver는 후속 과제.

## Linked working tree (git worktree)

git worktree로 만든 **linked working tree**는 `.git`이 디렉터리가 아니라 `gitdir: <경로>` 한 줄을 담은 **파일**이다. AVCS도 같은 방식을 쓴다: linked tree의 `.avcs`는 `avcsdir: <경로>` 한 줄을 담은 **포인터 파일**이고, 실제 스토어는 메인 체크아웃에 하나만 있다.

왜 필요한가: sidecar 모드에서 `.avcs/`는 git이 추적하지 않으므로 **git이 새 working tree로 스토어를 배달해 주지 않는다**. 그리고 AVCS의 루트 탐색은 git처럼 위로 올라가는데, linked tree는 보통 메인 체크아웃의 하위 경로가 아니라 위로 올라가도 스토어를 못 만난다. 포인터가 그 간극을 메운다.

```bash
cd <linked-working-tree>
avcs worktree attach            # 메인 체크아웃을 git으로 찾아 포인터를 쓴다
avcs worktree attach --to <dir> # git이 없거나 다른 스토어를 가리키고 싶을 때
avcs worktree status            # attached → <store> / own store: <path>
avcs worktree detach            # 포인터 제거 (실제 스토어는 절대 지우지 않는다)
```

훅이 설치돼 있으면 **수동 단계는 필요 없다**. `git worktree add`가 새 tree 안에서 `post-checkout`을 실행하고, 그 자리에서 포인터가 생긴다. 평범한 브랜치 전환은 아무것도 바꾸지 않는다.

### 하나의 스토어, working tree마다 다른 workspace

`scopeFor`는 현재 git 브랜치를 AVCS 스코프로 매핑한다([브랜치 → 스코프](#브랜치--스코프-매핑) 참조). working tree마다 브랜치가 다르므로 **스토어는 공유하되 스코프는 분리**된다 — git의 "하나의 object store + 여러 worktree"와 동형이다.

투영 위치는 헷갈리지 않는다: 포인터를 따라가도 **repo root는 그 working tree 자신**이고 스토어만 메인에 있다. `materialize`/`checkout`은 해당 tree에 쓰고, 워킹트리 캡처도 그 tree를 읽는다.

### 안전장치

- `avcs init`은 메인 체크아웃에 이미 스토어가 있는 linked tree에서 **멈추고** `avcs worktree attach`를 안내한다. 분기된 스토어는 서로를 영원히 모르는 두 히스토리가 되므로, 기본 경로에서는 만들 수 없게 했다. 의도적 분리는 `avcs init --force`.
- `avcs worktree attach`는 이미 진짜 스토어가 있는 디렉터리를 덮지 않고, `detach`는 진짜 스토어를 지우지 않는다.
- 포인터는 레포 공용 `info/exclude`에 등록되므로 git status가 더럽혀지지 않는다(`.avcs/.gitignore`는 스토어 *안*에 있어서 포인터에는 적용되지 않는다).
- **committed 모드에서는 attach를 거부한다.** 그 모드에서는 git이 이미 `.avcs`를 모든 working tree로 배달하므로 포인터가 git과 자리를 다툰다.

## 한계 (MVP)

- 훅은 **전체 워킹트리 커밋**을 가정한다(`git commit <부분파일>`은 미지원). `--no-verify`는 캡처를 건너뛴다.
- committed 모드의 refs 텍스트 충돌은 수동 해결.
- sidecar 모드의 히스토리는 git으로 이동하지 않는다(로컬/hub 전용) — 팀 도입 시 `avcs git-mode committed`.
- **squash 머지는 자동 land 판정이 불가능하다.** GitHub의 squash-and-merge는 머지 커밋을 남기지
  않으므로 reflog에 `merge <branch>`가 없다. 그 워크플로에서는 `avcs workspace land <ws>`가
  1급 경로다(훅은 아무것도 land하지 않았음을 명시적으로 알린다). CI가 land를 수행하는 것이
  최종형이다([17](17-sync-convergence.md)).
- **`workspaces.landed`는 전역 집합이다.** 여러 line이 같은 workspace 이름을 쓰면 의미가
  뒤섞인다([20](20-workspace-bridge.md) R3).
- **committed 모드 + linked working tree는 아직 지원하지 않는다.** git이 working tree마다 `.avcs` 사본을 배달하므로 스토어가 tree 수만큼 갈라진다. 그래서 그 조합에서는 attach가 거부된다.

## 관련 명령 요약

| 명령 | 역할 |
|---|---|
| `avcs init [--mode m] [--no-hooks]` | 레포 생성 + 모드 + 훅 설치 |
| `avcs git-mode [sidecar\|committed]` | 모드 표시/전환 |
| `avcs trunk [<branch>]` | base view를 나르는 브랜치 표시/설정 |
| `avcs workspace project <n> [--out d]` | workspace를 trunk view 위에 물리 투영 |
| `avcs workspace land <n> \| list` | workspace를 base에 합류 / 전체 목록(landed 표시) |
| `avcs git-sync -m <msg> [--commit]` | 수동 동기화 (커밋 직전까지 / 커밋까지) |
| `avcs verify-git [<commit>]` | git 커밋 ↔ checkpoint provenance 검증 |
| `avcs install-hooks [--force]` | 훅 5종 설치 |
| `avcs reindex` | entity index + op-log 재구축 (git pull 후 복구) |
| `avcs worktree attach [--to <dir>]` | linked working tree를 메인 체크아웃의 스토어에 연결 |
| `avcs worktree detach \| status` | 포인터 제거 / 스토어 위치 확인 |

## History import (programmatic)

`avcs import <dir>` ingests a working tree; it does not replay history, and it is
CLI-only. Servers and embedders that want "import this git repository, history
included" use the crate [`avcs-import`](../crates/avcs-import/README.md) (issue #63). The example is the
TypeScript module `@izagood/avcs/importer`, which it was ported from:

```ts
import { Repo } from "@izagood/avcs";
import { importGitHistory, gitCliSource } from "@izagood/avcs/importer";

const repo = await Repo.init(dir);
// a checkout dir, a bare repo, a *.bundle file, or a clone URL:
const result = await importGitHistory(repo, "https://example.com/some/repo.git", {
  onCommit: (done, sha) => console.log(done, sha),
});
```

- The walk is the **first-parent line** (`rev-list --first-parent --reverse`): a
  merge commit lands as its net mainline effect; side-branch internals are not
  replayed. AVCS history is an operation graph, not a diff replay.
- Mapping (no object-schema changes): one intent + session per commit (title =
  subject, owner = `git:<author-email>`), `put_file`/`delete_file` ops per
  changed path, `causalDeps` anchored on the previous frontier,
  `Co-authored-by:` trailers → `coAuthors`, and `declaredPurpose` carries the
  full message plus a `[git <sha>] <author> <date>` provenance line.
- `gitCliSource` shells out to `git` (like the rest of the bridge) and
  bare-clones URLs/bundles into a temp dir. The core stays git-independent: the
  import seam is the `GitHistorySource` interface — implement it yourself (e.g.
  over a parsed bundle) to import with **no git binary at all**.
- **Hardened for server use** (issue #71), because the source is usually
  untrusted input:
  - positional values (`dir`/`url`/`bundle`/`ref`) are rejected when they start
    with `-`, and a `--` terminator separates them from paths, so a value can
    never be read as a git option;
  - every invocation is bounded — `timeoutMs` (default 10 min) sets git's own
    stall bound (`http.lowSpeedLimit/Time`) plus a process-level backstop in its
    own process group, and a killed clone cleans its temp dir up;
  - **redirects are not followed** (`http.followRedirects=false`) and credential
    prompts are disabled. A caller that vetted a URL keeps that guarantee: git
    cannot pivot to another host on a 302, and never blocks on a prompt.
