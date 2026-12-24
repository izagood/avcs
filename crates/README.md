# Rust 구현

AVCS의 Rust 구현이다. TypeScript 구현(`src/`)과 **형식으로만** 맞물린다 — 같은 `.avcs` 디렉터리를
서로 읽고 쓰고, 같은 이력을 같은 트리로 접는다. `Repo` 계층(뷰·서명 관문·격리)과 허브, CLI, MCP 는 아직
TypeScript 에만 있고, npm 패키지에도 Rust 코드는 들어가지 않는다.

| crate | 맡은 것 | 대응하는 TS |
|---|---|---|
| `avcs-core` | 정규 JSON·CBOR·oid·ed25519·Lamport 시계 | `src/core` |
| `avcs-objects` | 오브젝트 타입 | `src/objects` |
| `avcs-reducer` | 상태 접기·줄 단위 3-way 머지·정책 | `src/reducer`, `src/merge`, `src/policy` |
| `avcs-store` | 디스크 저장소·로그·팩·ref·잠금·redaction·키 파일 | `src/store`, `src/api/keystore.ts` |

```sh
cargo test --workspace   # 단위 시험 + spec/canonical-vectors.json
npm run cross            # TS ↔ Rust 교차 왕복·상태 접기 차분 (test/cross)
AVCS_CROSS_SEED=<seed> npm run cross   # 차분 시험이 어긋났을 때 그 seed 만 다시
```

상태 접기 차분 시험은 고정한 seed 400 개와 매번 새로 뽑는 400 개를 돌린다. 머지·정책을 고칠 때는
`AVCS_CROSS_RUNS=15000` 처럼 늘려서 돌린다.

상대가 보낸 입력을 다루는 규칙:

- 배열·객체 중첩은 128 단계까지다. Rust 는 스택이 넘치면 프로세스가 죽으므로 상대가 보낸 바이트로 그렇게 되지 않게 막는다.
- 같은 까닭으로 작업의 조상 관계는 재귀 없이 구한다. 인과와 어긋난 lamport 를 단 긴 사슬도 접는다.
- redaction 은 대상 oid 의 형식을 검사한다. 맞지 않는 것은 건너뛰고 나머지를 적용한다.
- admin 은 이 기기에 등록된 root 공개키로 멤버십 서명이 확인된 것만 인정한다. root 키는 부르는 쪽이 넘기고, 저장소나
  상대에게서 받은 값을 쓰지 않는다. 멤버십이 있는데 넘긴 root 가 없으면 admin 은 없고, 결과에 그 까닭이 실린다.
- 폐기 기록도 root 서명이 있어야 한다. 폐기는 키에 걸리고 순서나 시각과 상관없이 이긴다. 다시 임명할 때는 새 키를 쓴다.
- 같은 멤버십이 다시 오면 root 서명이 확인되는 쪽을 남긴다. 그래서 root 키는 저장소를 열 때 넘긴다(`with_roots`).
  임명하는 키는 쓸 수 있는 공개키여야 한다.
- 한 번에 접는 양에는 상한이 있다(`avcs-reducer` 의 `Limit`). 넘으면 어느 상한인지 담은 오류를 내고 트리는 돌려주지
  않는다. 일부만 접거나 다르게 합치면 복제본끼리 트리가 갈린다.
  상한은 작업이 가리키는 내용만 세고, `reduce` 와 `materialize` 가 같은 답을 낸다.
- 모르는 종류의 작업이 있으면 접지 않고 오류를 낸다. 빼고 접으면 새 버전의 복제본과 트리가 조용히 갈린다.

일부러 TS 와 다르게 한 것:

- 다른 프로세스가 `pack` 을 하면 열려 있던 저장소도 새 팩을 알아본다.
- 이미 저장했는지는 팩까지 보고 판단한다. 같은 oid 가 여러 팩에 있으면 가장 새 팩의 것을 읽는다.
- 저장된 것을 읽을 수 없으면 같은 오브젝트가 다시 올 때 새로 쓴다. redaction 이나 undo 가 가리키는 blob 은 그대로 두고,
  아직 읽을 수 없다는 것을 결과(`Put::unreadable`)나 오류(`StoreError::Unreadable`)로 알린다. 스스로 되살리지 않는다.
  사람이 확인한 뒤 하는 복구 순서는 `Put::unreadable` 문서에 있다.
- 멤버십은 다른 오브젝트를 다 쓴 뒤에 하나씩, 잠금이 아직 자기 것인지 확인하고 제자리에 놓는다.
- `owner` 가 없는 잠금은 폴더의 수정 시각으로 버려졌는지 판단한다.
- 잠금을 쥔 쪽은 `owner` 가 자기가 쓴 것일 때만 갱신하고 지운다. 그래서 `owner` 끝에 잠금마다 다른 번호를 붙인다
  (`<pid>:<ms>:<n>`). TS 는 앞의 두 칸만 읽는다.
- `pack` 은 팩 번호를 먼저 잡고 나서 읽는다. 번호가 큰 팩일수록 나중에 읽은 것이다.
- 줄 단위 diff 는 표 한 칸에 1 비트만 쓴다. 메모리만 줄고 고르는 줄은 같다.

아직 옮기지 않은 것: 증분 접기(`src/reducer/incremental.ts`)와 그 스냅숏 캐시. 전체 접기와 결과가 같아야 하는
최적화이므로, Rust 는 언제나 전체를 접는다.
