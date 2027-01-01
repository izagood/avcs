# 26 — 서버 프로토콜

avcs 클라이언트가 서버와 말하는 규약. (공식 어휘는 **서버**다 — 이 역할을 가리키던 옛
용어 "hub" 는 옛 TypeScript API 이름(`@izagood/avcs/hub`, `startHub`)에만 남아 있고, 그 별칭 정리는
메이저 버전으로 미뤄 둔다. 파일명이 `26-hub-protocol.md` 인 것도 링크 안정성 때문이다.) **발명이 아니라 기록이다** — 참조 구현(`startHub`)과
독립 구현 하나가 이미 합의한 것을 적었다.

전제: 정규화와 oid 규칙은 `docs/24-canonical-interop.md` 가 정본이다. 이 문서는 그 위의 전송을
다룬다.

## 0. 최소 서버는 엔드포인트 3개다

클라이언트가 **없으면 실패하는** 것은 셋뿐이다.

```
GET  /have            보유 oid 전량
GET  /objects/:oid    객체 하나
POST /objects         객체 하나
```

나머지는 전부 선택이다. 클라이언트는 능력 광고(`GET /version`)를 보고, 광고가 없거나
엔드포인트가 `404`·`405`·`501` 을 주면 **스스로 예전 경로로 내려간다**. 이것이 설계 의도다 —
클라이언트 주석의 표현대로, avcs 는 "자기가 통제하지 않는 배포"를 상대하는 공개 클라이언트다.

**서버가 부분 구현이어도 1급 시민이다.** 읽기 전용 미러라면 `POST /objects` 없이 두 개만
서빙해도 클론이 된다.

## 1. 주소 공간

프로토콜 경로는 서버가 정하는 접두사 뒤에 온다.

```
참조 구현     http://host:4000/have              (저장소 하나 = 서버 하나)
멀티테넌트    https://host/<org>/<repo>/have     (접두사가 저장소를 고른다)
```

클라이언트는 remote URL 을 그대로 접두사로 쓴다. 즉 `https://host/acme/web` 을 remote 로
등록하면 `https://host/acme/web/have` 를 부른다. **서버는 접두사를 자유롭게 정한다.**

## 2. 인코딩

- 와이어는 **JSON** 이다. 요청·응답 모두.
- **저장은 자유다.** 참조 구현은 정규 CBOR 로 저장하지만 oid 는 정규 JSON 파생이고 와이어도
  JSON 이다. 이 분리가 의도된 것이다 — 저장을 바꿔도 oid 가 안 바뀐다.
- 객체는 `oid` 필드를 **포함해서** 오간다. 받는 쪽은 그것을 신뢰하지 않고 내용에서 다시
  계산한다(§7).

## 3. 능력 협상 — `GET /version`

```json
{
  "name": "avcs-hub",
  "protocol": 5,
  "materializer": "avcs-text3/0.3.0",
  "gated": false,
  "auth": "none",
  "integrate": true,
  "integratePreview": false,
  "events": true,
  "batch": true,
  "batchMaxBytes": 8388608,
  "reduced": true,
  "reducedTreeMaxEntries": 50000
}
```

| 필드 | 뜻 | 없거나 false 면 |
|---|---|---|
| `name` | 구현 이름. 진단용이고 클라이언트 동작을 바꾸지 않는다 | — |
| `protocol` | 프로토콜 버전(현재 **5**) | — |
| `gated` | 이 서버가 **비멤버의 푸시를 격리**하는가. 객체 수준 권한이고 `auth`(전송 수준)와 다르다 | 열린 서버 — 누구의 푸시든 받는다 |
| `materializer` | 환원기 버전 — 같은 연산 집합이 같은 트리를 내는지의 근거 | — |
| `auth` | `"required"` 면 쓰기에 서명이 필요하다 | 클라이언트가 서명 없이 시도 |
| `integrate` | 통합 큐를 서빙한다 | `POST /finalize` 로 폴백 |
| `events` | 라이브 롱폴을 서빙한다 | 주기 폴링 |
| `batch` | 배치 전송을 서빙한다 | 객체당 요청 1회 |
| `batchMaxBytes` | 이 서버가 받는 최대 본문 | 클라이언트가 `413` 으로 발견 |
| `reduced` | 파생 상태 읽기(`/reduced` · `/reduced/blob`)를 서빙한다 — [27](27-derived-state-endpoint.md) | 복제하는 클라이언트는 아무것도 바꾸지 않는다. 얇은 클라이언트는 이 서버에서는 못 한다고 판단한다 |
| `reducedTreeMaxEntries` | `/reduced` 가 `tree` 를 실어 주는 최대 항목 수. `reduced` 가 참이면 반드시 있다 | — |

`/version` 자체가 없어도 된다. 그때 클라이언트는 **모든 능력을 off 로 가정**한다.

> `batchMaxBytes` 를 광고하는 이유: 없으면 클라이언트가 한계를 `413` 으로 발견해야 하고, 그건
> 실패를 통해 배우는 것이다. 광고하면 처음부터 맞는 크기로 자른다.

## 4. 객체 평면

### 4-1. `GET /have` — 필수

응답은 **oid 문자열 배열**이다(객체가 아니다).

```json
["operation_ab12…", "checkpoint_cd34…", "blob_ef56…"]
```

푸시 협상(클라이언트가 보낼 것을 고른다)과 풀 발견(받을 것을 고른다) 양쪽에 쓰인다.

### 4-2. `GET /sync?since=N` — 선택

`/have` 의 증분판. 객체 로그의 인덱스 `N` **이후**에 추가된 oid 와 새 커서를 준다.

```json
{ "oids": ["operation_ab12…"], "cursor": 1841 }
```

- `since=0`, 또는 범위를 벗어난 값이면 전량과 현재 커서를 준다.
- 커서는 **추가 순서의 인덱스**다. 서버는 객체 로그를 재정렬하지 않아야 한다.
- 같은 oid 가 `/sync`·`/events` 에 다시 나올 수 있고, 커서는 다시 적힌 줄도 센다. 다시 나온 oid 는 서버가 가진
  사본의 서명이 바뀌었을 수 있다는 뜻이다. 이미 가진 oid 를 건너뛰는 클라이언트도 그대로 동작한다.
- **정확성이 커서에 의존하지 않는다.** 잘못된 커서는 최악의 경우 더 많이 전송할 뿐이다.
  그래서 커서를 못 지키는 서버는 이 엔드포인트를 안 서빙하면 된다.

### 4-3. `GET /objects/:oid` — 필수

객체 JSON, 없으면 `404`. `404` 는 정상 응답이다 — 클라이언트는 축출 경쟁으로 보고 건너뛴다.

### 4-4. `POST /objects` — 필수

본문이 객체 하나. 응답:

| 상태 | 본문 | 뜻 |
|---|---|---|
| `200` | `{ "oid": "operation_ab12…" }` | 저장됐다(또는 이미 있었다) |
| `400` | `{ "error": "…" }` | 형식이 틀렸다 |
| `401` | `{ "error": "…" }` | 서명이 없거나 유효하지 않다 |
| `403` | `{ "error": "…" }` | 서명은 유효하나 권한이 없다 |
| `413` | `{ "error": "…" }` | 본문이 너무 크다 |
| `429` | `{ "error": "…" }` + `retry-after` | 스로틀 |

`200` 은 **멱등**이다. 같은 객체를 다시 보내면 같은 oid 로 `200` 이다 — 내용주소이므로.

### 4-5. `POST /objects/batch` — 선택

```json
{ "objects": [ {…}, {…} ] }
```

응답은 **객체마다 판정**을 준다. 하나가 거부돼도 나머지는 저장된다.

```json
{ "results": [
  { "oid": "operation_ab12…", "status": "stored" },
  { "oid": "operation_cd34…", "status": "rejected", "reason": "…" }
] }
```

`400` 은 `{ objects: [...] }` 형태가 아닐 때, `413` 은 개수·크기 한계를 넘을 때다.

### 4-6. `POST /objects/fetch` — 선택

```json
{ "oids": ["operation_ab12…", "operation_cd34…"] }
```

```json
{ "objects": [ {…}, {…} ], "truncated": false }
```

- 없는 oid 는 **조용히 빠진다**(에러가 아니다).
- `truncated: true` 면 응답 크기 한계에 걸린 것이다. 클라이언트는 **아직 안 온 것만** 다시
  묻고, 진전이 없으면 멈춘다. 서버는 매 응답에 **최소 하나**를 담아야 한다 — 그러지 않으면
  클라이언트가 진전 없음으로 판단하고 포기한다.

## 5. 거버넌스 평면

### `GET /refs` — 선택

```json
{ "refs": { "policy": "policy_ab…", "member:human:h": "membership_cd…", "head:main": "checkpoint_ef…" } }
```

클라이언트는 **접두사가 맞는 것만** 채택한다: `policy`, `member:`, `protection:`, `head:`.
작업 ref(`view:*`, `checkpoint:*`)는 로컬에 남는다.

그리고 **가리키는 객체를 이미 들고 있을 때만** 채택한다. 이 조건이 중요하다 — 없는 주소를
가리키는 ref 를 채택하면 그것을 읽는 게이트가 실패하고, 그 실패가 정책 판정의 얼굴을 하고
나온다.

### `GET /landed` · `POST /landed` — 선택

```json
{ "landed": ["feature-x", "hotfix-y"] }
```

land 된 workspace 이름의 집합. `/refs` 와 방향이 다르다 — 거버넌스는 hub 가 권위지만
**land 는 `avcs land` 를 실행한 replica 가 authoring 한다.** 그래서 이 하나는 클라이언트가
POST 로 올리고, 다른 replica 가 GET 으로 받아 간다.

**양쪽 다 합집합이다. 치환이 아니다.** `landWorkspace` 는 멱등 추가 전용이고 unland 는
없으므로([16](16-workspace-scope.md) §5) 집합은 커지기만 한다. 그래서 두 집합을 합치는 것이
이름을 잃지 않고, 도착 순서에도 무관하다 — CAS 없이 수렴한다.

이 경로가 없으면 land 는 **조용히 유실된다.** 이름 배열을 담은 blob 은 일반 객체로 push 되어
hub 에 멀쩡히 있지만 그것을 가리키는 ref 가 못 간다. 받는 쪽은 landed 집합이 비어 있으니
그 workspace 의 op 를 base view 에서 도로 걸러내고, push 는 성공을 보고했는데 clone 은 land
이전 트리를 낸다. 서빙하지 않는 hub 를 향한 클라이언트는 이 요청을 best-effort 로 흘린다.

## 6. 판정 평면

### 6-1. `POST /finalize` — 선택

head 를 CAS 로 전진시킨다. 옛 경로이고, `integrate` 를 서빙하지 않는 서버가 이것만 둔다.

```json
{ "view": "main", "newCheckpoint": "checkpoint_ab…", "parentHead": "checkpoint_cd…", "by": "human:h", "sig": "…" }
```

| 상태 | 뜻 |
|---|---|
| `200` | 전진했다 |
| `403` | 서명이 주장하는 멤버의 것이 아니다 |
| `409` | head 가 그 사이 움직였다 (CAS 실패) |
| `422` | 정책이 거부했다 |

`parentHead` 는 생략 가능하고, 그때는 CAS 없이 전진한다.

### 6-2. `POST /integrate` — 선택

통합 큐. 판정 다섯 종이 있고 **상태 코드가 판정을 나른다**.

```json
{ "view": "main", "checkpoint": "checkpoint_ab…", "by": "human:h", "ticketId": "…", "sig": "…" }
```

| 판정 | 상태 | 뜻 |
|---|---|---|
| `advanced` | `200` | 랜딩했다. `head` 를 함께 준다 |
| `queued` | `202` | 다른 티켓이 진행 중이다. **같은 티켓으로 재시도**하라 |
| `conflict` | `409` | 충돌. 수리 패킷을 함께 준다 |
| `needs_evidence` | `428` | 요구된 검사의 증거가 필요하다. 검증할 트리 해시를 준다 |
| `rejected` | `422` | 정책이 거부했다 |

**`queued` 는 "pull 해서 다시 하라" 가 아니다.** 연산은 append-only 이므로 같은 티켓을
재제출하면 새 head 위로 다시 환원된다. 클라이언트에게 로컬 히스토리를 버리라고 요구하는
판정은 이 프로토콜에 없다.

`ticketId` 는 **멱등 키**다. 같은 티켓으로 다시 제출하면 서버는 이전 판정을 재생한다 —
네트워크 재시도·에이전트 재시도·잡 재실행이 전부 이 경로로 온다.

### 6-3. `GET /events?since=N&timeoutMs=M` — 선택

라이브 수렴 롱폴. `since` 는 `/sync` 와 **같은 커서**다(의미가 하나다).

- 커서 이후 새 oid 가 있으면 즉시 응답.
- 따라잡았으면 변화가 있을 때까지 파킹, 타임아웃이면 빈 목록으로 하트비트.
- 응답은 **매번 거버넌스 ref 전체**를 함께 담는다 — 객체가 추가되지 않아도 head 전진이
  보이게.

### 6-4. `GET /reduced?view=<name>` · `GET /reduced/blob/:oid?view=<name>` — 선택

파생 상태 읽기. **복제하지 않는 클라이언트**(웹 UI · 봇 · 다른 언어)가 판정과 트리 지도를 묻는다.
근거와 결정은 [27](27-derived-state-endpoint.md); 여기는 와이어만 기록한다.

```json
{
  "view": "main",
  "cursor": 1421,
  "materializer": "avcs-text3/0.3.1",
  "treeHash": "9f2c…",
  "statuses": { "operation_ab12…": "accepted", "operation_cd34…": "needs_decision" },
  "headOps": ["operation_ab12…"],
  "conflicts": [],
  "fileConflicts": [],
  "blockedReasons": { "operation_ef56…": "requiredCheck `test` unsatisfied" },
  "untrustedEvidence": 0,
  "tree": { "src/a.ts": "blob_1a2b…", "README.md": "blob_3c4d…" },
  "synth": ["blob_1a2b…"],
  "treeOmitted": false
}
```

- `view` 생략 시 `main`. 없는 view 는 `404`.
- `cursor` 는 `/sync` · `/events` 와 **같은 커서**다 — 이 판정이 objlog 의 어느 시점 것인지.
- `statuses` 는 이 view 가 보는 op 전량 → `proposed` · `validating` · `accepted` · `rejected` ·
  `superseded` · `needs_decision` · `quarantined` 중 하나.
- `tree` 는 경로 → blob oid. **내용은 없다** — `GET /objects/:oid` 로 필요한 것만 가져온다.
- `synth` ⊂ `tree` 의 값. 3-way 병합 결과는 어느 저장된 blob 도 아니라 **이 oid 들만**
  `/objects/:oid` 에 없다. 바이트는 `GET /reduced/blob/:oid?view=` 가 준다 —
  `{ "oid", "data": "<base64>", "encoding": "base64" }`. 저장된 blob 은 거기서 `404`(두 경로는
  겹치지 않는다). `If-Match` 가 현재 ETag 와 다르면 `412` — `/reduced` 를 다시 읽으라는 뜻.
- `treeOmitted: true` 면 `tree` · `synth` 가 빠져 있다. **판정 필드는 그대로다.** `tree` 가
  `reducedTreeMaxEntries` 를 넘으면 서버는 **잘라 주지 않고 뺀다** — 잘린 객체 목록은 부분이지만
  잘린 트리는 틀린 트리다. 트리가 필요한 클라이언트는 복제로 내려간다.
- 응답에는 항상 `ETag` 가 있다. `If-None-Match` 가 일치하면 `304`, 본문 없음. ETag 는
  클라이언트에게 불투명하다 — 되돌려 줄 뿐이다.
- **이 응답은 권위가 아니다.** 어느 복제본이든 같은 입력에서 같은 값을 계산한다. 복제하는
  클라이언트는 자기 환원을 우선하고, 다르면 `cursor` 와 `materializer` 로 진단한다.
- `protocol` 은 올리지 않는다(§9). 능력은 `reduced` 플래그로만 광고한다.

## 7. 인증

SSH 를 그대로 옮긴 모양이다. 비밀이 전송되지 않는다.

```
~/.ssh/id_ed25519   →  로컬 액터의 개인키
authorized_keys     →  서버의 member:<keyId> → Membership.publicKey
challenge-response  →  요청 자체에 대한 서명
```

헤더:

```
Authorization: AVCS-Sig keyId="human:h", ts="2026-08-31T08:00:00.000Z",
               nonce="<base64url>", scope="/acme/web", sig="<base64>", bsig="<base64>",
               origin="https://hub.example", osig="<base64>"
```

서명 대상(정규 요청):

```
METHOD \n path \n ts \n nonce \n sha256hex(body) [\n scope]
```

- `path` 는 **서버 접두사를 뺀** 프로토콜 경로다(`/objects/fetch`, `/have`).
- `body` 는 보낼 본문 그대로. 없으면 빈 문자열의 sha256.
- ed25519 서명이고 `signMessage`/`verifyMessage` 가 정본이다.

**서명이 둘인 이유.** `sig` 는 scope 없는 재료를 덮고, `bsig` 는 scope 를 포함한 재료를 덮는다.
하나로 합치면 배포된 검증자 전부가 모든 요청을 거부한다 — 실제로 첫 시도에서 그렇게 됐다.
scope 를 **요구하는** 서버는 `bsig` 를 검사하고, 옛 서버는 `sig` 만 보고 계속 동작한다.

**접속한 서버의 주소 — `origin` 과 `osig`.** 클라이언트는 서명하는 모든 요청에 이 둘을 더한다.
`osig` 는 다음 아홉 줄을 줄바꿈(`\n`)으로 이은 글의 서명이다. 끝에는 줄바꿈이 없다.

```
avcs-request/1
<origin>
<scope>                 없으면 빈 줄
<METHOD>
<path>
<query>                 `?` 를 포함한 조회 글. 없으면 빈 줄
<ts>
<nonce>
<sha256hex(body)>
```

`origin` 은 클라이언트가 실제로 접속한 주소의 `scheme://host[:port]` 이다.

- 소문자로 적는다. https 의 443 과 http 의 80 은 빼고, 다른 포트는 앞의 0 없이 적는다.
- IPv6 는 대괄호 안에 줄인 표준 모양으로 적는다(`https://[2001:db8::1]:8443`).
- 사용자 이름, 경로, 끝의 `/` 는 넣지 않는다.
- 포트는 1~65535 의 숫자만 된다. 아니면 요청을 보내지 않는다.

클라이언트는 서버의 답에 따라 이 둘을 빼거나 다른 주소로 다시 서명하지 않는다. 서명한 요청에 온
`401` 의 `code` 가 `wrong_origin` 이면 접속한 주소를 보여 주고 멈춘다. 이 칸을 모르는 서버는 무시한다.

**리다이렉트.** 클라이언트는 따라가지 않는다. `301`·`302`·`303`·`307`·`308` 을 받으면 더 보내지 않고
멈추며, 가리킨 서버를 `scheme://host[:port]` 로 보여 준다. 상태 번호가 이 가운데 하나면 답의 머리를 읽지
못해도 같다. `Location` 의 제어 글자는 풀어 쓴다.

**서버가 보낸 글.** 클라이언트는 서버의 글을 자기 안내와 섞지 않는다. 서버가 보낸 글이라고 적고 따옴표
안에 한 줄, 300자까지 보여 준다. 따옴표, 제어 글자, 보이지 않는 글자, 글의 방향을 바꾸는 글자는 풀어
쓴다. 영문, 숫자, `_` 만 남긴 글에 `AVCS_HUB_TOKEN` 이 있으면(대소문자를 가리지 않는다) 글 대신 숨겼다는
것만 알린다. 자격 없이 보낸 읽기가 `401` 이면 서버의 글을 보여 주지 않는다. 그러니 서버는 까닭을 짧게
적고, 토큰을 설정하는 방법은 거기에 적지 않는다.

**판정 평면의 답.** 클라이언트는 `/finalize`, `/integrate`, `/integrations/:ticketId` 의 답에서 아는 칸만
넘겨주고 나머지는 버린다.

- oid, 해시, 시각은 모양이 맞을 때만, `verdict` 나 `code` 같은 낱말은 아는 것일 때만 보여 준다.
  `ticketId` 는 영문, 숫자, `.`, `_`, `-` 로 1~128자다.
- 글은 안쪽 칸에 있어도 위와 같이 보여 준다. 충돌의 `key` 도 글이다. 숨기는 것은 칸마다 따로 한다.
- 충돌의 `id` 는 서버의 것을 쓰지 않고, 받은 그대로의 `key` 로 계산한다. `key` 가 없으면 `id` 도 없다.

신선도: `ts` 가 서버 시계와 기본 5분 이상 벌어지면 거부. `nonce` 는 창 안에서 재사용 금지.

읽기 서명은 **가산적**이다. 서명이 없으면 헤더가 없고, 읽기가 공개인 서버는 무시한다.

### 읽기 전용 토큰 — `Authorization: Bearer`

서명은 개인이나 장수 머신에 맞고, 그것이 옳은 기본값이다. **단명 독자**에는 맞지 않는다.
비공개 저장소를 clone 한 뒤 사라지는 CI 잡·컨테이너·샌드박스에 서명 키를 주는 것은,
실행마다 멤버 키를 발급·회수해야 하고 **읽기만 필요한 프로세스에 쓰기를 서명할 수 있는
키**를 넣는 일이다.

git 은 이것을 전송 하나로 풀지 않았다 — SSH 는 키, HTTPS 는 토큰이다. CI 가 실제로 clone
할 때 쓰는 것은 토큰이고, 실행마다 주입되고 저장소 하나로 좁혀지고 스스로 만료한다.

그래서 **읽기에만** 두 번째 형태를 둔다.

```
Authorization: Bearer <token>
```

- 클라이언트는 서명 키가 **없을 때만** 이 헤더를 보낸다. 키가 있으면 서명이 이긴다 —
  서명은 메서드와 본문을 덮으므로 더 강한 자격이고, 토큰을 우선하면 환경변수가 설정된
  기존 독자가 조용히 강등된다. avcs 가 저절로 만든 키는 예외다: 서버가 모르는 키일 수 있으므로,
  토큰이 있으면 읽기는 토큰으로 하고 쓰기에만 서명한다. 서버가 그 토큰에 `401` 을 주면 같은
  읽기를 그 키로 서명해 한 번만 더 보낸다(토큰을 받지 않는 서버일 수 있다).
  그 서명이 통하면(`2xx`) 같은 명령의 그 뒤 읽기는 처음부터 서명한다. 이 기억은 디스크에 남기지
  않는다. 서명도 통하지 않으면 기억하지 않고, 다음 읽기는 다시 토큰부터 보낸다.
- 출처는 `AVCS_HUB_TOKEN` 환경변수다. 빈 값·공백은 "미설정"으로 다룬다(셸에서 미설정
  변수가 그렇게 도착한다). 개행이 든 값은 **거부**한다 — HTTP 헤더에 들어가는 자리다.
- 토큰을 쓸 서버, 곧 토큰을 발급한 서버는 `AVCS_HUB_TOKEN_ORIGIN` 환경변수에 적는다. **적지 않은 토큰은
  어느 서버에도 보내지 않는다.** 모양은 위의 `origin` 과 같고, 같은
  방법으로 모양을 맞춘 뒤 글자 그대로 견준다. 스킴이나 포트가 다르면 다른 서버다.
  - 접속한 서버와 다르거나 적지 않았으면 토큰이 없는 것처럼 하고, 그렇다고 알린다. 키가 있으면(저절로 만든
    키도) 처음부터 서명하고 없으면 자격 없이 읽는다.
  - 자격 없이 보낸 읽기에 서버가 `401` 을 주면 토큰을 보내지 않은 까닭을 보여 주고 멈춘다. 주소가 다르면 두
    주소를, 적지 않았으면 발급한 서버의 주소를 적으라고 보여 준다. 접속한 주소를 적으라고 권하지 않는다.
  - 서명한 요청이나 쓰기에 온 `401` 은 토큰과 상관없다. 서버가 보낸 글을 보여 준다.
  - 빈 값은 적지 않은 것이다. 읽을 수 없거나 사용자 이름·경로(끝의 `/` 포함)·조회 글이 있으면 요청을
    보내지 않고 멈춘다.
  - 환경변수에서만 읽는다. 저장소의 `.avcs` 나 서버의 답으로 정하지 않는다.
- **쓰기에는 보내지 않는다.** `POST /objects`·`/finalize`·`/integrate` 는 서명을 계속 요구한다.
  토큰은 환경변수로 전달되는데, 그것은 신뢰가 덜한 프로세스가 가진 채널이다. 쓰기를 열면
  새어 나간 환경변수 하나로 객체를 밀어 넣고 view 를 전진시킬 수 있다.
- 토큰의 형식·수명·범위는 **서버가 정한다.** 프로토콜은 문자열을 실어 보낼 뿐이다. 그러니 읽기만
  되는 토큰을 쓴다. avcshub 라면 `maxRole: reader` 로 만든다.

토큰은 평문 HTTP 에서도 그대로 실린다 — `http.extraHeader` 와 같은 성질이다. 신뢰할 수
없는 네트워크에서는 TLS 를 쓰라. 로컬 개발을 막지 않기 위해 클라이언트가 스킴을 강제하지는
않는다.

## 8. 객체를 신뢰하지 않는 방법

받은 객체의 `oid` 필드를 **믿지 않는다.** 내용에서 다시 계산하고, 계산된 주소에 저장한다.

거부가 아니라 **재계산**이라는 점이 중요하다. 거부는 판단이 필요하고 판단은 틀릴 수 있지만,
주소를 내용에서 다시 계산하는 것은 판단이 없다. 변조된 객체는 **자기 oid 에 착지**하고 원본
자리를 뺏지 못한다. 참조 구현의 주석 표현대로 — "lands it at its own oid rather than poisoning
ours."

그래서 서버는 입구마다 검증을 다시 쓸 필요가 없다. content-addressing 이 그 자체로 방어다.

## 9. 프로토콜 버전

`protocol` 은 정수 하나이고 현재 **5** 다.

- **능력을 더하는 변경은 버전을 올리지 않는다.** `GET /version` 의 플래그로 광고하고, 모르는
  클라이언트는 폴백한다. 배치 전송(`batch`)이 그렇게 들어왔다.
- 버전을 올리는 것은 **기존 계약의 의미가 바뀔 때**다. 그때도 서버는 옛 의미를 계속 서빙할
  수 있어야 한다.
- 클라이언트는 자기가 모르는 더 높은 버전을 봤을 때 **거부하지 않는다** — 아는 능력만 쓴다.

## 10. 서버를 만들 때 흔히 틀리는 것

| | 증상 |
|---|---|
| 키 정렬을 "알파벳 순" 으로 | `A` 와 `a` 가 뒤집혀 oid 가 갈린다. 코드포인트 순이다(`docs/24`) |
| 비-ASCII 값을 `\uXXXX` 로 이스케이프 | 바이트가 달라 oid 가 갈린다. UTF-8 그대로 둔다 |
| 없는 oid 에 `404` 대신 에러 | 클라이언트가 축출 경쟁으로 보고 넘어가지 못한다 |
| `truncated` 응답에 아무것도 담지 않음 | 클라이언트가 진전 없음으로 판단하고 포기한다 |
| `/refs` 에서 없는 객체를 가리키는 ref 를 노출 | 그것을 읽는 게이트가 실패하고, 정책 판정처럼 보인다 |
| `queued` 를 "클라이언트가 pull 해야 함" 으로 해석 | 재제출이 정상 경로다. 로컬 히스토리를 버리게 하는 판정은 없다 |
| `ticketId` 를 무시 | 재시도가 중복 랜딩이 된다 |
| `/reduced` 의 `tree` 를 잘라서 준다 | 없는 파일이 "삭제됨" 으로 읽힌다. 상한을 넘으면 빼고 `treeOmitted: true` 로 말한다 |
| 합성 blob 을 저장소에 넣거나 `/objects/:oid` 에서 찾게 한다 | 합성 바이트는 저장소에 없고 있어서도 안 된다(redaction 이 평문을 남긴다). `synth` 로 표시하고 `/reduced/blob` 으로 준다 |

## 11. 적합성 — 자기 서버를 검증한다

명세는 읽고 오해할 수 있다. 오해를 **실패로 바꿔 주는 것**이 적합성 스위트다.

```bash
npm run reference   # 참조 구현(TypeScript)을 고정한 커밋에서 reference/ 로 받는다. 한 번만
AVCS_CONFORMANCE_URL=https://your.hub/acme/web npm run conformance
```

URL 을 주지 않으면 참조 구현을 띄워 잰다 — 그래서 스위트 자체가 CI 에서 계속 검증된다.

실행 파일을 주면 스위트가 직접 띄워 잰다(R0 — 다른 언어 구현을 CI 한 줄로 재기 위해). 빈 임시 디렉터리와 빈 포트로
`<bin> serve <dir> --port <port>` 를 부르고 `GET /have` 가 200 을 줄 때까지 기다린다. 인자 모양은
`AVCS_CONFORMANCE_BIN_ARGS`(`{dir}`·`{port}` 자리표시자)로 바꾼다. URL 이 있으면 URL 이 이긴다.

```bash
AVCS_CONFORMANCE_BIN=/path/to/avcs-rs npm run conformance
```
제3자가 돌리는 명령과 우리가 돌리는 명령이 **같고**, 다른 것은 URL 하나뿐이다.

### 레벨

**누적**이다. 상위가 하위를 포함하므로 "queue 통과" 는 "core 통과" 를 뜻한다.

| 레벨 | 무엇을 재나 | 요구 |
|---|---|---|
| `core` | 필수 3개. **이것만으로 클론이 되고 treeHash 가 일치한다** | — |
| `sync` | 증분 발견(`/sync` 커서)과 배치 전송 | `batch: true` |
| `governance` | 거버넌스 ref 배포(`/refs`)와 land 집합 교환(`/landed`) | `/refs` 가 404 가 아님 |
| `queue` | 통합 큐와 라이브 이벤트 | `integrate`·`events: true` |

**광고하지 않는 능력의 레벨은 건너뛴다 — 실패가 아니다.** 부분 구현 서버가 1급 시민이라는
것이 §0 의 약속이므로, 스위트가 그것을 실패로 처리하면 약속을 어기는 쪽이 스위트가 된다.
건너뛴 이유는 로그에 남는다(`(skip queue: 적용 레벨 = core, sync)`).

### 확장 — 사다리 밖

레벨은 누적이지만 **서로 독립인 능력은 그 순서에 끼울 자리가 없다** — 끝에 두면 통합 큐 없는
읽기 전용 미러가 도달하지 못하고, 중간에 두면 오늘 `queue` 인 서버가 강등된다. 그래서 확장은
자기 플래그가 참일 때만 재고 **어느 레벨의 결과도 바꾸지 않는다.** 배지는 레벨 + 확장으로 읽는다:
`queue +reduced`, `core +reduced`.

| 확장 | 무엇을 재나 | 요구 |
|---|---|---|
| `reduced` | 서버의 판정·트리가 **같은 객체로 로컬 환원한 것과 같은가**(core 가 재지 않는 서버측 projection), ETag/304, 잘라 주지 않음, 합성 blob 경로 | `reduced: true` |

광고하지 않으면 건너뛴다 — `(skip reduced: 광고 없음)`.

### 게이트된 서버

쓰기가 `401`·`403` 이면 그 검사를 **거기서 멈춘다** — 프로토콜에 맞는 응답이므로
실패가 아니다.

쓰기 자격을 주면 그 검사들이 실제로 잰다:

```bash
AVCS_CONFORMANCE_KEYID=human:ci \
AVCS_CONFORMANCE_PRIVATE_KEY_FILE=./ci-key.pem \
AVCS_CONFORMANCE_URL=https://your.hub/acme/web npm run conformance
```

스위트는 클라이언트와 같은 재료(메서드·경로·본문·URL 경로 = scope)로 AVCS-Sig 를
만든다. 자격이 없으면 종전대로 401/403 에서 조기 반환한다 — 측정하지 않음이지 실패가
아니다.

### 스위트가 실제로 실패하는가

참조 구현이 통과하는 것은 당연하고, 그것만으로는 스위트가 아무것도 증명하지 않는다. 그래서
일부러 어긋난 최소 서버를 세워 각 단언이 그것을 잡는지 함께 검증한다
(`test/conformance/detects-nonconforming.test.ts`) — `/have` 가 객체를 주는 서버, 없는 oid 에
`500` 을 주는 서버, `POST` 가 문자열을 주는 서버, 주장한 oid 를 믿는 서버.
