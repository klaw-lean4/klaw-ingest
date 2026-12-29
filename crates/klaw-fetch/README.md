# klaw-fetch — law.go.kr OpenAPI 전체 스냅샷 수집기 (Rust)

국가법령정보 공동활용 OPEN API 활용가이드(`https://open.law.go.kr/LSO/openApi/guideList.do`, 전체 195개 가이드) 기준 열거 가능한 **93개 타깃**을 수집하는 순수 Rust 도구입니다(구 파이썬 수집기는 퇴역했으며 동일한 스냅샷 디렉터리 계약을 유지합니다).

## 특징

- **전역 속도 제한**: 비동기 `RateLimiter`(`--rps`, `[1.0, 20.0]` 범위 클램프, 기본 `4.0`)가 모든 작업자(목록·본문)의 요청 간격을 전역으로 제어합니다.
- **스트리밍 XML 검증·파싱**: `quick-xml`로 응답의 균형·HTML 오류·미제공 메시지(`없습니다` 등)를 판별하고, 페이지 단위 파싱 후 원본 바이트를 즉시 해제해 메모리를 절약합니다.
- **원자적 저장·이어받기**: 모든 파일은 같은 디렉터리의 고유한 임시 파일(`O_EXCL` + `fsync`)을 거쳐 `rename` 으로 바꿔 쓰며, 이미 받은 목록 페이지와 본문 XML은 자동으로 건너뜁니다.
- **목록 대조**: 전수 실행(`--limit 0`)에서는 페이지별 기대 건수와 `totalCnt`·고유 일련번호 수가 모두 같아야 하며, 다른 타깃의 페이지(`<target>` 불일치)·일련번호 빈 항목·필드 중복은 오류로 멈춥니다.
- **종료 판정**: 중단(SIGINT/SIGTERM), 타깃 실패, `--nts-limit` 절단은 `incomplete`/`interrupted` phase 와 비-0 종료 코드(1, 중단은 130)로 보고합니다. 자동화가 부분 스냅샷을 완료로 오인하지 않습니다.
- **unavailable 기록의 범위**: `unavailable.jsonl` 항목은 `serial`·`eff`·라우팅(`law`/`nts`)이 모두 같을 때만 건너뛰므로, 나중에 `--include-nts`나 `--nts-staging`을 주거나 시행일이 바뀌면 다시 시도합니다.
- **증분 재사용(`--reuse-from`)**: 이전 스냅샷에서 `serial`과 `eff`가 동일한 본문 XML을 수정하지 않고 하드링크(실패 시 복사)로 재사용합니다.
- **인증키 보호**: `--oc`, `--oc-file`, `KLAW_OC`, `LAW_OC` 순으로 읽고, 로그·오류·`failed.jsonl`에서 `OC=`/`oc=` 값을 `***`로 가립니다.

## 사용법

```bash
# 빌드 및 단위 시험
cargo build --locked --release -p klaw-fetch
cargo test --locked -p klaw-fetch

# 타깃 목록 확인
target/release/klaw-fetch --dry-run --snapshot snap/test

# 래퍼 스크립트로 실행 (환경변수 KLAW_OC 권장)
KLAW_OC=<인증키> bash scripts/fetch/fetch_all_rs.sh --reuse-from snap/prev snap/$(date +%F) 4 4

# 일부 타깃 스모크 시험
KLAW_OC=<인증키> target/release/klaw-fetch \
  --snapshot snap/smoke --targets law,ppc,moelCgmExpc --limit 2 --rps 4 --workers 4
```

주요 옵션:
- `--base-url` (기본 `https://www.law.go.kr/DRF`): API 기본 주소. 쿼리·조각(`?x=1`, `#frag`)·자격 증명이 붙은 주소는 거부하고, `http://` 는 loopback 시험 서버에만 허용합니다(인증키가 평문으로 나가지 않게).
- `--tier` (`existing` | `core` | `bulk` | `all`, 기본 `all`): 수집 계층 선택
- `--targets <a,b,...>`: 특정 타깃만 실행 (`--tier` 무시)
- `--reuse-from <dir>`: 이전 스냅샷에서 무변경 본문 하드링크 재사용. 본문 날짜 태그가 없는 타깃은 이전 `manifest.jsonl` 의 해시까지 대조해, 시행일이 같아도 본문 파일이 바뀐 경우 다시 받습니다.
- 목록 XML 은 저장 전에 인증키(`OC`)를 마스킹하며, UTF-8 이 아닌 목록도 바이트 단위로 마스킹합니다. `429` 응답의 `Retry-After` 는 초 수와 HTTP-date 형태를 모두 따릅니다.
- `--oc-file <path>`: 인증키 파일 경로 (`KLAW_OC`/`LAW_OC` 환경변수도 지원)
- `--limit <n>`: 타깃별 최대 건수(목록 페이지 수도 비례 제한, `0`=전체)
- `--list-only`: 본문 타깃도 목록만 수집
- `--include-nts`: 국세법령정보시스템(`taxlaw.nts.go.kr`) 본문 수집 활성화 (`prec`의 국세법령정보시스템 건과 `ntsCgmExpc`·`moefCgmExpc` 본문 포함)
- `--nts-rps <f64>` / `--nts-workers <n>` / `--nts-max-consecutive-fails <n>` (기본 `3.0` / `4` / `30`): 국세법령정보시스템 전용 속도 제한 및 연속 실패 서킷 브레이커
- `--nts-staging <dir>` / `--nts-limit <n>`: 기존 스테이징 XML 하드링크 재사용 및 라이브 NTS 요청 수 상한(잘린 몫이 있으면 `incomplete` 로 끝납니다)
- `--nts-action-url <url>` / `--nts-law-prec-url <url>` (기본 `https://taxlaw.nts.go.kr/action.do` / `https://www.law.go.kr/LSW/precInfoP.do`): 국세법령정보시스템 `action.do` 및 판례 리다이렉트 조회 엔드포인트 재지정. `klaw-fetch-nts`와 동일하게 `https://` 또는 루프백 전용 `http://`(`localhost`, `127.0.0.0/8`, `::1`)만 허용하고, 쿼리·조각·자격 증명(userinfo) 포함 주소는 요청 전(`--dry-run` 포함)에 거부하며 파싱 실패 오류에도 원문 URL을 노출하지 않습니다.
- `--rps`·`--nts-rps` 는 유한한 양수, `--workers`·`--nts-workers` 는 `1..=512` 만 받고, 없는 `--reuse-from`·`--nts-staging` 경로와 `--targets` 의 중복 항목은 실행 전에 걸러집니다.

단독 국세법령정보시스템 CLI(`klaw-fetch-nts`)도 판례(`batch`, `scrape`)와 법령해석(`batch-cgm`, `scrape-cgm`)을 지원하며, 시험용 엔드포인트 재지정 옵션(`--nts-action-url`, `--nts-law-prec-url`; `http://`는 루프백 전용, 쿼리·조각·자격 증명 거부)을 제공합니다.

## 환경변수

| 우선순위 | 환경변수 / 옵션 | 설명 |
|---:|---|---|
| 1 | `--oc <KEY>` | 명령행 `OC` 인증키 직접 지정 (`klaw-fetch`) |
| 2 | `--oc-file <PATH>` | 인증키 파일 경로 직접 지정 (`klaw-fetch`) |
| 3 | `KLAW_OC` | 국가법령정보 OpenAPI `OC` 인증키 환경변수 (권장; 로그·오류·목록 XML·`failed.jsonl`에서 자동 마스킹) |
| 4 | `LAW_OC` | `KLAW_OC` 미설정 시 하위 호환 폴백 환경변수 |

`klaw-fetch-nts`는 공개 국세법령정보시스템 엔드포인트를 조회하므로 별도 인증키 환경변수를 읽지 않습니다.

## 타깃 구성 (93개)

| 계층 | 수 | 구성 |
|---|---:|---|
| `existing` | 9 | `law`, `admrul`, `ordin`, `prec`(국세법령정보시스템 본문 건너뜀), `detc`, `expc`, `decc`, `trty`, `licbyl`(목록 전용) |
| `core` | 78 | 위원회 결정문 12, 중앙부처 1차 해석 39(`moefCgmExpc`·`ntsCgmExpc`는 목록 전용), 특별행정심판 4, 감사원 사전컨설팅 1, 학칙·공단·공공기관 3, 행정규칙·자치법규 별표 목록 2, 법령 확장·연계·영문·시행예정·부가서비스 16(`eflaw_current`, `eflaw_upcoming`, `elaw`, `lsStmd`, `oldAndNew`, `thdCmp_cite`, `thdCmp_deleg`, `admrulOldAndNew`, `lsDelegated`, `lsRlt`, `lnkLs`, `drlaw`, `lnkOrd`, `lsAbrv`, `delHst`, `oneview`), 법령용어 `lstrm` |
| `bulk` | 6 | `lstrmAI`(목록), `dlytrm`(목록), `eflaw_history`(`nw=1`), `lstrmRlt`, `lstrmRltJo`, `dlytrmRlt` |

## 제외된 API (`guideList.do` 기준)

- **모바일 (`mobileYn=Y`, 20)**: 데스크톱 API의 모바일 미러
- **맞춤형 (`couse*`, 6)**: 사용자별 `vcode` 필요, 본체 법령/행정규칙/자치법규의 부분집합
- **조항호목 단건 (`eflawjosub`, `lawjosub`, 2)**: 전체 법령 XML 본문에 포함
- **지능형 검색 (`aiSearch`, `aiRltLs`, 2)**: 자유 텍스트 질의 검색(전수 열거 불가)
- **일자·조문 변경 피드 (`lsHstInf`, `lsJoHstInf`, 3)**: `regDt` 또는 `ID+JO` 필수(전체 연혁은 `eflaw_history` + `delHst`로 확보)
- **HTML 전용 연혁 (`lsHistory`, 2)**: XML 연혁 `eflaw_history`(`nw=1`)로 대체
- **역방향 조문→법령용어 (`joRltLstrm`, 1)**: `(ID, JO)` 건별 조회 필수(이분 그래프는 `lstrmRltJo`로 확보)
