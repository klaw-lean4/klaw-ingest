# 법령 원문 수집기

릴리스에는 법령 원문이 들어 있지 않습니다. 이 수집기로 law.go.kr Open API에서 직접 받습니다(#155).

## 준비

1. law.go.kr Open API 인증키(OC)를 받습니다. https://open.law.go.kr 에서 회원 가입 뒤 Open API 사용을 신청합니다.
2. Rust 툴체인(`cargo`) 또는 빌드된 `target/release/klaw-fetch` 바이너리가 필요합니다.

인증키는 저장소, 커밋, 이슈, 로그에 남기지 않습니다(AGENTS.md 규칙 6). 수집기는 오류 메시지에서 키를 가립니다.

## 받기

```bash
# 전체 (끊겨도 다시 돌리면 이어받음. fetch_all.sh 는 fetch_all_rs.sh 로 위임됨)
bash scripts/fetch/fetch_all.sh --oc <인증키> snap/$(date +%F)

# 셸 기록에 키를 남기지 않으려면 환경변수로
read -rs KLAW_OC && export KLAW_OC
bash scripts/fetch/fetch_all.sh snap/$(date +%F)

# 일부 유형만 (공백 또는 쉼표 구분)
KLAW_FETCH_TARGETS="law admrul" bash scripts/fetch/fetch_all.sh --oc <인증키> snap/$(date +%F)

# 한 유형, 처음 몇 건만 (시험용)
KLAW_OC=<인증키> target/release/klaw-fetch --targets law --snapshot snap/test --limit 20
```

기본 속도는 초당 4건, 동시 요청 4개입니다(`fetch_all.sh <스냅샷> <rps> <workers>`). 공용 API이므로 올리지 않는 것을 권합니다.

옵션은 스냅샷 디렉터리 앞에 둡니다. 모르는 옵션, 여분 위치 인자, 중복 옵션, 빈 값, 서로 충돌하는 조합(`--tier`와 `--targets`, `--no-nts`와 `--nts-*`, `--oc`와 `--oc-file`)은 수집 시작 전에 사용법 오류(종료 코드 2)로 거부합니다. 중복 타깃은 경고와 함께 한 번만 수집합니다. `KLAW_FETCH_TARGETS`가 설정돼 있는데 비어 있으면 전체 수집으로 넓히지 않고 거부하므로, 전체 수집을 원하면 환경변수를 지우세요. 인증키 앞뒤 공백은 다듬고 내부 공백은 거부하며, 공백뿐인 `KLAW_OC`/`LAW_OC`는 다른 출처로 넘어가지 않고 오류로 드러납니다(빈 값은 미설정으로 봅니다). 빈 값이나 공백·여러 줄이 든 `--oc-file`은 거부하고, 다른 사용자가 읽을 수 있는 `--oc-file`은 경고합니다(권한 `600` 권장). 스냅샷 디렉터리와 `--reuse-from`이 같은 디렉터리면 거부합니다.

래퍼는 낡은 `klaw-fetch` 바이너리를 그대로 실행하지 않습니다. `cargo`를 쓸 수 있으면(`CARGO` 환경변수로 지정한 cargo 포함) 매번 빌드 단계를 거쳐 `cargo` 지문 판정에 맡기고(바뀐 게 없으면 cargo가 건너뜁니다), 쓸 수 없을 때만 수정 시각으로 판정하되 소스 시각이 바이너리와 같아도 낡은 것으로 봅니다. 빌드 결과를 바꾸는 환경 변수(`RUSTFLAGS`, `CARGO_BUILD_RUSTFLAGS`, `RUSTC`, `CARGO_PROFILE_RELEASE_*`, `CARGO_TARGET_*_RUSTFLAGS` 등)나 cargo 설정의 `rustflags`·`profile.release`·`env`가 걸려 있는데 cargo가 없으면 판정할 수 없어 거부합니다. 빌드 산출물 위치는 `CARGO_TARGET_DIR`(또는 `CARGO_BUILD_TARGET_DIR`)와 `CARGO_BUILD_TARGET`를 따릅니다. cargo가 읽는 설정(현재 디렉터리와 매니페스트 디렉터리의 모든 상위 `.cargo/config.toml`·`.cargo/config`, `$CARGO_HOME` 아래 두 파일)의 `build.target-dir`·`build.target`은 래퍼가 해석하지 않으므로(따옴표 키·중첩 인라인 테이블 같은 표기 변형도 봅니다), 그 설정을 쓰면 대응 환경변수도 같은 값으로 지정해야 합니다(지정하지 않으면 시작 전에 거부하고, 설정을 읽을 수 없어도 거부합니다).

| 유형 | 내용 | 대략 건수(2026-12) |
|---|---|---:|
| `law` | 법령 | 5,600 |
| `admrul` | 행정규칙 | 24,000 |
| `ordin` | 자치법규 | 162,000 |
| `detc` | 헌재결정례 | 38,000 |
| `expc` | 법령해석례 | 9,000 |
| `prec` | 판례 (국세법령정보시스템 본문 없는 것은 건너뜀) | 175,000 |
| `decc` | 행정심판례 | 35,000 |
| `trty` | 조약 | 3,600 |
| `licbyl` | 별표·서식 (목록만) | 40,000 |

## 국세법령정보시스템 판례·해석례 본문 (#349, #445)

기본 `law.go.kr` 본문 응답이 비어 있는 국세법령정보시스템 출처 본문(판례 `prec` 약 5만 건 등)은 래퍼(`fetch_all.sh`·`fetch_all_rs.sh`)가 기본으로 함께 받습니다(OC 인증키 불필요). 빼려면 `--no-nts`를 주세요. `klaw-fetch` 바이너리를 직접 실행할 때는 `--include-nts`를 붙여야 합니다. 전용 `klaw-fetch-nts` 바이너리로 따로 받을 수도 있습니다.

```bash
# 전체 스냅샷 수집 (국세법령정보시스템 본문 기본 포함)
KLAW_OC=<인증키> bash scripts/fetch/fetch_all.sh snap/$(date +%F)

# 국세법령정보시스템 본문 빼고 받기
KLAW_OC=<인증키> bash scripts/fetch/fetch_all.sh --no-nts snap/$(date +%F)

# 스냅샷의 prec 카탈로그에서 국세법령정보시스템 항목만 단독 수집
target/release/klaw-fetch-nts \
  --catalog snap/$(date +%F)/prec/catalog.jsonl \
  --staging snap/$(date +%F)/prec/body

# 처음 몇 건만 (시험용)
target/release/klaw-fetch-nts --catalog ... --staging ... --limit 20
```

- 전역 속도 제한: 모든 스레드가 `RateLimiter`(`--rps`, 기본 3.0)를 공유합니다. taxlaw.nts.go.kr은 동시 요청이 쌓이면 502가 쏟아져(50 동시 벤치에서 502 46%) 성공 처리량 상한이 약 3 req/s입니다. 올리지 마세요. `law.go.kr`의 `302 Location` 헤더에서 `ntstDcmId`만 추출하고 `taxlaw.nts.go.kr` 본문 API만 호출하므로 건당 `taxlaw.nts.go.kr` 요청은 1회입니다.
- 재개 안전: 이미 받은 `<일련번호>.xml`은 건너뛰므로 끊겨도 다시 돌리면 이어받습니다. 502·타임아웃·연결 오류는 최대 2회 재시도(2초/5초 백오프)하며, 연속 실패가 `--max-consecutive-fails`(기본 30)에 도달하면 서버 부하를 막기 위해 조기 중단합니다(`nts_batch.DONE` 미생성, 종료 코드 2).
- 출력은 klaw와 같은 PrecService XML이며, 진행·실패 기록(`nts_progress.jsonl`, `nts_failed.jsonl`, 완료 시 `nts_batch.DONE`)은 스테이징 디렉터리에 남습니다.
- 사건종류명·코드를 채우려면 `--evt-map`에 일련번호별 사건종류 jsonl을 줄 수 있습니다.

## 구조

```
snap/<날짜>/
  status.json                 유형별 진행 상황
  <유형>/list/page_NNNNN.xml  목록 페이지
  <유형>/catalog.jsonl        목록에서 뽑은 항목(일련번호, ID, 이름, 종류, 시행일)
  <유형>/body/<일련번호>.xml  본문
  <유형>/manifest.jsonl       받은 본문의 바이트와 sha256
  <유형>/unavailable.jsonl    API가 본문 없음으로 답한 항목
  <유형>/failed.jsonl         재시도 뒤에도 실패한 항목(있을 때만)
```

`target/release/klaw-build full --snap snap/<날짜>`가 이 구조를 그대로 읽습니다.

## Rust 전체 OpenAPI 수집기 (`klaw-fetch`)

국가법령정보 공동활용 OPEN API 활용가이드(`guideList.do`, 195개 API) 중 열거 가능한 **93개 타깃**(기존 9 + 핵심 누락 78 + 대용량 연혁·지식베이스 6)을 수집하는 Rust 워크스페이스 크레이트가 있습니다. 자세한 타깃 목록·제외 사유는 [`crates/klaw-fetch/README.md`](../../crates/klaw-fetch/README.md)를 참고하세요.

```bash
# 전체 93개 타깃 (기본 속도: 초당 4건, 동시 작업자 4개)
KLAW_OC=<인증키> bash scripts/fetch/fetch_all_rs.sh snap/$(date +%F)

# 이전 스냅샷의 무변경 본문을 하드링크로 재사용 (국세법령정보시스템 본문 기본 포함)
KLAW_OC=<인증키> bash scripts/fetch/fetch_all_rs.sh --reuse-from snap/2026-12-09 snap/$(date +%F)

# 단계별 선택 (existing | core | bulk | all)
KLAW_OC=<인증키> bash scripts/fetch/fetch_all_rs.sh --tier core snap/$(date +%F) 4 4
```

기존 스냅샷 디렉터리 구조(`status.json`, `list/`, `body/`, `catalog.jsonl`, `manifest.jsonl`, `unavailable.jsonl`, `failed.jsonl`)를 그대로 유지합니다.

> 다음 적재로 미룬 `eflaw_current`, `eflaw_upcoming`, `lstrmRltJo` 3종은 `--targets`를 지정하지 않은 기본 수집에서 제외됩니다. 레시피는 남아 있으므로 `--targets eflaw_upcoming`처럼 명시하면 그대로 수집합니다.

## 릴리스의 입력과 맞춰 보기

릴리스마다 그 결과를 만든 스냅샷의 목록이 있습니다. 요약은 저장소 `data/snapshots/<날짜>.json`과 릴리스 자산 `snapshot-<날짜>.json`, 파일별 목록은 릴리스 자산 `snapshot-files-<날짜>.jsonl.gz`입니다.

```bash
target/release/klaw-tools snapshot-manifest verify snap/<날짜> data/snapshots/<날짜>.json \
  --files snapshot-files-<날짜>.jsonl.gz
```

마지막 줄이 `SNAPSHOT SAME`이면 릴리스와 같은 입력입니다. 법령은 계속 바뀌고 API는 지난 시점의 목록을 그대로 다시 주지 않으므로, 다른 날 받은 스냅샷은 보통 `SNAPSHOT DIFFERS`가 나오고 다른 유형과 파일을 알려 줍니다.

## 출처

팀 공용 서버에서 2026-12-09 스냅샷을 받을 때 쓰던 스크립트를 저장소로 옮겼습니다. 옮기면서 https 기본 주소, `--base-url`, `KLAW_OC` 환경변수, 오류 메시지의 키 가리기, 스냅샷 디렉터리 필수 인자, 보수적인 기본 속도(초당 4건)를 더했습니다.