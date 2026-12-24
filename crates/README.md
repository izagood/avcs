# Rust 구현

AVCS의 Rust 구현이다. TypeScript 구현(`src/`)과 **형식으로만** 맞물린다 — 같은 `.avcs` 디렉터리를
서로 읽고 쓴다. 지금은 코어까지다. 상태 접기(reducer)·머지·정책, CLI, MCP 는 아직 TypeScript 에만 있고,
npm 패키지에도 Rust 코드는 들어가지 않는다.

| crate | 맡은 것 | 대응하는 TS |
|---|---|---|
| `avcs-core` | 정규 JSON·CBOR·oid·ed25519·Lamport 시계 | `src/core` |
| `avcs-objects` | 오브젝트 타입 | `src/objects` |
| `avcs-store` | 디스크 저장소·로그·팩·ref·잠금·redaction·키 파일 | `src/store`, `src/api/keystore.ts` |

```sh
cargo test --workspace   # 단위 시험 + spec/canonical-vectors.json
npm run cross            # TS ↔ Rust 교차 왕복 (test/cross)
```

일부러 TS 와 다르게 한 것:

- 배열·객체 중첩은 128 단계까지다. Rust 는 스택이 넘치면 프로세스가 죽으므로 상대가 보낸 바이트로 그렇게 되지 않게 막는다.
- 다른 프로세스가 `pack` 을 하면 열려 있던 저장소도 새 팩을 알아본다.
