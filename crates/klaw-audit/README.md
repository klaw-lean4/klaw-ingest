# klaw-audit

구 파이썬 원문 감사 도구(현재 퇴역)를 대체해 전체 빌드(`klaw-build full`)의 스냅샷 원문 XML 감사를 순수 Rust 로 수행하는 도구입니다 (`klaw-lean4#180`, `#366`, `klaw-ingest#10`, `#13`).
Python 보조 프로세스 없이 빠른 부분집합 스캐너(`src/scan.rs`)와 표준 XML 폴백(`roxmltree`)만으로 `source_audit.json` 을 생성합니다.
결정적 코드만 씁니다. 파이프라인에 LLM 은 없습니다.

## 구성

| 단계 | Rust 구현 |
|---|---|
| 빠른 부분집합 판정 | `src/scan.rs` `scan_bytes_with_partial` (UTF-8·UTF-16 직접 판정 + 오류 위치 이전 부분 집계 + `AttrSet` 선형 속성 중복 검사) |
| 표준·반복 XML 폴백 | `src/main.rs` `decode_xml_text` + `parse_fallback`(`roxmltree`) / `parse_iterative_no_dtd`(깊은 중첩·대량 이름공간 비재귀 폴백) |
| 디렉터리·심볼릭 링크·잔재 정리 | `xml_files`, `validate_out_path`, `purge_validated_stale_output` (비일반 파일 거부, 심볼릭 링크 이중 계수 방지, 실패 시 옛 `source_audit.json` 제거) |
| JSONL 대조·결과 출력 | `audit_jsonl_records`, `src/json.rs` (`semantic_scope` 검증 필터링·`invalid_semantic_scope` 분리, `manifest == body` 양방향 대조, 손상 JSONL `null` 구분) |

## 빌드와 쓰기

```bash
cargo build --locked --release -p klaw-audit
target/release/klaw-audit --snap SNAP --out OUT [--jobs N] [--semantic-scope S]... [--prefetch N]
```

- `--jobs` 기본값은 `sysconf(_SC_NPROCESSORS_ONLN)` 이며, 출력의 `"jobs"` 는 `min(jobs, cpu_count)` 입니다.
- `--out` 은 스냅샷 루트(`--snap`)와 다른 출력 디렉터리여야 합니다.
- `--prefetch N`(기본 512): `posix_fadvise(WILLNEED)` 미리 읽기 창 크기(0 이면 끔).
- 옛 호환 옵션(`--python`, `--ksem`)은 더 이상 쓰이지 않으며 전달 시 경고를 남기고 무시합니다.
- 표준 오류에 `[klaw-audit] files=N invalid=M` 요약을 남기고, `source_audit.json` 최상위에 검증된 `semantic_scope`(거부된 항목은 `invalid_semantic_scope`), `invalid_xml_files`, `structural_error_count`, `structural_errors`, `categories`(카테고리별 `in_semantic_scope` 포함)를 기록합니다.
- `klaw-audit scan FILE...` 은 빠른 스캐너 + 폴백 검증까지 마친 파일별 판정을 JSONL 로 출력하며, 유효하지 않은 XML·읽기 실패가 하나라도 있으면 종료 코드 `1`(내부 파서 오류 시 `2`)을 돌려줍니다.

## 환경변수

`klaw-audit` 런타임은 환경변수를 읽지 않으며 모든 동작이 CLI 인자(`--snap`, `--out`, `--jobs`, `--semantic-scope`, `--prefetch`)로만 제어됩니다(구 파이썬 보조 경로용 `KLAW_KSEM_DIR` 환경변수는 퇴역해 효과가 없습니다).

## 판정과 폴백 방식

1. `src/scan.rs` 빠른 스캐너는 DOCTYPE·처리 지시(PI)·이름공간이 없는 표준 UTF-8/UTF-16 법령 XML 부분집합에서 할당 없이 즉시 `Valid` 판정을 내립니다.
2. 부분집합 밖의 문서(PI, DOCTYPE, 이름공간, XML 1.1, `US-ASCII`·`ISO-8859-1` 인코딩 선언 등)나 문법 오류가 의심되는 문서는 `Defer` 로 넘겨 `decode_xml_text` + `roxmltree::Document::parse_with_options` 로 엄격히 검증합니다.
3. 최종 실패 시 오류 지점 이전까지의 부분 집계(루트·요소 수·글자 수)와 오류 예시를 보존해 집계합니다.

## 맞춘 함정

- 글자 수: 뿌리 안에서 태그(여는·닫는) 사이 글자 조각마다, 파이썬 `str.strip()` 공백(U+001C–1F, U+0085, U+00A0,
  U+1680, U+2000–200A, U+2028/2029, U+202F, U+205F, U+3000 포함)만이 아니면 `len()`(코드 포인트 수)을 더합니다.
  `text`/`tail` 규칙과 같습니다. 주석은 조각을 끊지 않습니다(TreeBuilder 가 주석을 버리고 글자를 잇습니다).
  CDATA 는 글자로 셉니다.
- expat 줄 끝 정규화: `\r\n` → 한 글자, 홀로 선 `\r` → `\n`. `&#13;` 은 정규화하지 않습니다.
- `rglob` 은 심볼릭 링크 디렉터리 안으로 들어가지 않고, 숨김 파일을 포함하며, `.XML` 은 고르지 않습니다.
  정렬은 경로 조각 목록 비교(3.12 `_parts_normcase`).
- `catalog.jsonl` 등의 줄 수는 보편 줄바꿈(`\r` 도 줄 끝)으로 셉니다.
- `licbyl` 의 `body_missing_records` 는 `null`.
- 주의(파이썬의 동작, 그대로 둠): XML 선언이 `euc-kr` 같은 다중 바이트 인코딩이면 파이썬 `iterparse` 가
  `ValueError: multi-byte encodings are not supported` 를 내는데 `_scan_xml` 이 잡지 않아 단계 전체가 죽습니다.
  Rust 도 이런 선언을 인코딩 불일치로 거부해 해당 파일을 무효로 집계합니다.
  2026-12-09 스냅샷 표본에는 이런 파일이 없습니다.

## 대조

현행 대조는 Rust 단위·통합 시험으로 합니다(구 파이썬 대조 스크립트 경로는 퇴역).

```bash
cargo test --locked -p klaw-audit
```

- 인코딩 별칭, 심볼릭 링크 이중 계수(처리 순서 무관), 손상 JSONL `null`, `serial` 경계는
  `issue_10_*` 시험이, `semantic_scope` 필터링·실패 시 옛 결과 제거·`manifest == body`·`scan` 종료 코드·깊은 이름공간 비재귀 폴백·대량 속성 선형 검사는 `issue_13_*` 시험이 양성·음성 대조로 고정합니다.

## 역사적 포팅 측정 기록 (2026-12-09 스냅샷)

> 아래 표는 구 파이썬 원문 감사기를 Rust `klaw-audit` 로 이관할 당시(2026-12-09 스냅샷, `--jobs 2`, `/usr/bin/time -f "%e s %M KB"`) `source_audit.json`·표준 출력·종료 코드 바이트 일치를 확인한 역사적 측정 기록입니다.

| 입력 | 파일 | 구 파이썬 | Rust | 결과 |
|---|---|---|---|---|
| (a) 가짜 스냅샷(tests/samples + 깨진 XML 30개, 하위 디렉터리, 숨김·심볼릭 링크 파일, `.XML`, 목록만 있는 유형 등), jobs 1·2 | 46 | | | 불일치 0 (포팅 초기 미룬 30개도 현행은 내장 `roxmltree` 폴백이 단독 처리) |
| (b) 9개 유형 전체에서 50번째마다(body+list) | 8192 | 306.7 s (차가움) / 30.7 s, 24 MB | 0.46–0.69 s, 7 MB | 불일치 0, 미룸 0 |
| (c) `expc` 전체 | 9069 | 37.4 s (차가움) / 1.21 s, 29 MB | 0.32–0.45 s, 6 MB | 불일치 0, 미룸 0 |
| (c) `decc` 전체 | 35706 | 4.6 s (따뜻함), 67 MB | 140 s (차가움, 미리 읽기 없음) / 1.5 s (jobs 2) / 2.6 s (jobs 1), 13 MB | 불일치 0, 미룸 0 |
| fuzz (seed 1·2·3, 각 50196건) | | | | 불일치 0. Rust 가 유효로 판정한 약 14.5k건이 모두 파이썬 유효·집계 같음. 파이썬 유효인데 Rust 가 미룬 것 117–215건(PI, XML 1.1 선언, DOCTYPE, 이름공간, 범위 밖 이름 글자, UTF-16) |

**이 단계는 디스크 대기가 대부분입니다.** 따뜻한 캐시에서는 파이썬도 빠릅니다(decc 433 MB 4.6 s).
전체 빌드의 1252 s(약 7 GB, 41만 파일 → 5.6 MB/s)는 작은 파일을 차례로 읽는 디스크 대기입니다.
그래서 Rust 는 창(기본 512 파일)마다 다음 창 파일에 `posix_fadvise(WILLNEED)` 로 미리 읽기를 걸어 읽기 큐를 깊게 합니다
(`--prefetch N`, 0 이면 끔; 결과에는 영향 없음, 페이지 캐시만 채움). 같은 크기의 서로 다른 차가운 표본
(prec+ordin+detc 에서 50번째마다, 6526 파일)으로 견준 값:

| 차가운 표본 | 시간 | 최대 RSS |
|---|---|---|
| 파이썬 jobs 2 | 20.6 s, 20.0 s | 24 MB |
| Rust jobs 2, 미리 읽기 끔 | 30.0 s, 25.5 s | 5 MB |
| Rust jobs 2, 미리 읽기 512 | 5.46 s, 5.51 s | 5 MB |
| Rust jobs 2, 미리 읽기 2048 | 5.44 s | 5 MB |
| 같은 표본 따뜻할 때: 파이썬 / Rust | 1.18 s / 0.34 s | |

전체 스냅샷 추정: 파이썬 실측 1252 s → Rust(미리 읽기) 약 1252 × 5.5/20 ≈ **340 s** (차가운 캐시, 디스크 상태에 따라 다름),
따뜻한 캐시에서는 바이트 비례로 파이썬 약 75 s → Rust 약 25 s. 최대 RSS 는 가장 큰 파일 하나 × 작업자 수 정도(표본에서 5–13 MB).

## 현행 정책 및 주의 (v2 순수 Rust)

- **파이프라인 통합**: 구 파이썬 빌드·도우미 경로는 퇴역했으며 현행 v2는 순수 Rust 스캐너(`scan.rs`) + `roxmltree` 폴백으로 단독 동작합니다.
- **심볼릭 링크·하드링크 정책 (`INV-02`)**: 스냅샷 전역 `seen_xml_inodes`로 카테고리·`body`/`list` 교차 심볼릭 링크 XML의 이중 계수를 차단하고 `structural_errors`에 기록합니다. 일반 파일 하드링크(`!is_symlink`)는 의도적으로 각 경로별 실파일로 계수합니다.
- **손상 JSONL 구분 (`INV-03`)**: 읽기·파싱에 실패한 `catalog.jsonl`·`manifest.jsonl`·`unavailable.jsonl`은 `0`과 혼동되지 않도록 JSON에서 `null`, 표준 출력 요약에서 `catalog=null`로 표기합니다.
- **`semantic_scope` 및 전 카테고리 감사 계약 (`#13`)**: 하위 소비자인 `klaw-tools readme-sync`가 스냅샷 전 카테고리의 물리 집계를 필요로 하므로, `klaw-audit`는 항상 스냅샷 전체 카테고리의 XML·JSONL 물리 무결성을 감사하고 검증을 통과한 의미 분석 범위만 최상위 `semantic_scope`(및 카테고리별 `in_semantic_scope`)에 기록합니다. 잘못된 `--semantic-scope` 인자는 `structural_errors`와 `invalid_semantic_scope`로 분리되어 `semantic_scope`를 오염시키지 않습니다.
- **실패 시 옛 결과 제거 및 결정론 유지 (`INV-06`, `INV-07`, `#13`)**: 동일 스냅샷 입력에 대해 바이트 단위로 동일한 `source_audit.json`을 보장하기 위해 실행 시각이나 `--out` 호스트 경로는 결과 JSON에 넣지 않으며, 대신 새 결과를 쓰지 못하고 종료되는 모든 실패 경로(종료 코드 1·2)에서 기존 `out/source_audit.json`을 먼저 제거해 낡은 결과가 현재 결과처럼 읽히지 않게 합니다.
- **`manifest` 양방향 대조 및 `list` 페이지 역할 분리 (`INV-02`, `#13`)**: `manifest.jsonl`이 존재할 때는 `manifest ⊆ body`뿐 아니라 `body ⊆ manifest`(`manifest == body`)까지 양방향 검증합니다. 반면 `list/page_NNNNN.xml`은 개별 `serial` 파일이 아닌 페이지 단위 목록 응답(`TargetSpec`별 태그 스키마 상이)이므로 페이지→`catalog.jsonl` 추출 정합은 생성 주체인 `klaw-fetch`(`parse_list_page_checked`)가 검증하고 `klaw-audit`는 `list/*.xml` 전건의 XML 문법 유효성을 검증합니다.
