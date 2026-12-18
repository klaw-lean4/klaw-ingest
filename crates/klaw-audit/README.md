# klaw-audit

`ksem/source_audit.py`(전체 빌드 `kbuild.py full` 의 `all-source-xml-audit` 단계)를 Rust 로 옮긴 것입니다 (#180).
같은 인자를 받아 **같은 바이트의 `source_audit.json`**, 같은 표준 출력, 같은 종료 코드를 냅니다.
결정적 코드만 씁니다. 파이프라인에 LLM 은 없습니다.

## 옮긴 것

| 파이썬 (`ksem/source_audit.py`) | Rust |
|---|---|
| `_scan_xml` | `src/scan.rs` `scan_bytes` (엄격한 부분집합 스캐너, 아래) + 미룬 파일은 파이썬 `_scan_xml` 그대로 |
| `_scan_files` | `src/main.rs` `summarize` |
| `_xml_files` | `xml_files` (3.12 `rglob("*.xml")` + `is_file`, 경로 조각 사전순 정렬) |
| `_line_count` | `line_count` (보편 줄바꿈 `\r`, `\r\n`, `\n`) |
| `scan_sources`, `main` | `main` |
| `json.dumps(..., ensure_ascii=False, indent=2)` | `src/json.rs` |

## 빌드와 쓰기

```bash
source ~/.cargo/env
cargo build --locked --release -p klaw-audit
target/release/klaw-audit --snap SNAP --out OUT [--jobs N] [--semantic-scope S]... \
    [--python python3] [--ksem <저장소>/ksem]
```

- 인자 뜻은 `source_audit.py` 와 같습니다. `--jobs` 기본값은 `os.cpu_count()`(= `sysconf(_SC_NPROCESSORS_ONLN)`),
  출력의 `"jobs"` 는 파이썬처럼 `min(jobs, cpu_count)` 입니다.
- `--ksem` 이 없으면 `KLAW_KSEM_DIR`, 그다음 실행 파일 위쪽 디렉터리에서 `ksem/source_audit.py` 를 찾습니다.
- 파이썬 쪽에서 쓰려면 `kbuild.py` 의 `audit_command` 를 `[<klaw-audit>, "--snap", snap, "--out", out, "--jobs", N,
  "--semantic-scope", ..., "--ksem", HERE]` 로 바꾸면 됩니다. 나머지 인자와 결과 파일 이름은 같습니다.
- `--prefetch N`(기본 512): 미리 읽기 창 크기(아래 "측정"). 0 이면 끕니다.
- 표준 오류에 `[klaw-audit] files=N deferred-to-python=M` 한 줄을 더 씁니다(표준 출력은 파이썬과 같음).
- `klaw-audit scan FILE...` 은 대조·퍼징용입니다. 파일마다 스캐너 판정만 JSONL 로 냅니다(미루지 않음).

## 판정을 미루는 방식

파이썬은 `ET.iterparse`(expat 2.6.1)로 읽고, 잘못된 파일에는 `str(ET.ParseError)` 문구와
**오류 직전까지 센 부분 집계**(요소 수·글자 수, 합계에 더해짐)를 남깁니다. Rust 는 expat 문구를 재현하지 않습니다.
대신 스캐너는 확실히 판단할 수 있는 부분집합에서만 `Valid` 를 내고, 그 밖은 모두 `Defer` 로 돌립니다.
미룬 파일은 모아 파이썬 프로세스 하나(`python3 -I -c …`, `source_audit._scan_xml` 을 import)에 넘겨 다시 읽습니다.
그래서 오류 파일의 문구·부분 집계·`error_examples` 순서가 파이썬과 같습니다.

직접 판정하는 부분집합(`src/scan.rs` 머리 주석):
- UTF-8(BOM 없음 또는 UTF-8 BOM), XML 선언은 없거나 `version="1.0"` + `encoding="UTF-8"`(대소문자 무시) + `standalone="yes|no"`.
- DOCTYPE·처리 지시(PI)·이름공간(`:`·`xmlns`) 없음.
- 이름 글자는 ASCII `[A-Za-z_][A-Za-z0-9._-]*`, 한글 음절 U+AC00–D7A3, 한자 U+4E00–9FA5
  (expat 에서 두 범위 전체가 이름 시작·이름 글자로 받아들여짐을 전수 확인).
- 참조는 미리 정의된 다섯 엔티티와 XML Char 인 문자 참조.
- 이 부분집합 안의 문법 오류(태그 짝, `]]>`, 주석 안 `--`, 중복 속성, 속성 값의 `<`, 정의 안 된 엔티티,
  잘못된 UTF-8, XML Char 가 아닌 글자(C0 제어 문자, U+FFFE/FFFF), 뿌리 뒤 글자 등)도 모두 `Defer` 입니다.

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
  Rust 는 이런 파일을 미뤄 파이썬 도우미가 같은 예외로 죽으므로, Rust 도 실패로 끝납니다(종료 코드 2, 파이썬은 1).
  2026-12-09 스냅샷 표본에는 이런 파일이 없습니다.

## 대조

```bash
python3 rust/klaw-audit/compare.py [--tmp DIR] fuzz [--seed N] [--count N] [--base FILE...]
python3 rust/klaw-audit/compare.py [--tmp DIR] snap SNAPDIR [--jobs 2] [--semantic-scope S]...
```

- `fuzz`: 손으로 쓴 깨진 XML 약 130개 + 무작위 변형(기호·제어 문자·잘못된 UTF-8·주석·CDATA·참조 끼워 넣기, 지우기,
  복제) + 무작위 생성 문서. 불일치 = Rust 가 유효라 했는데 파이썬이 오류, 또는 둘 다 유효인데 (뿌리, 요소, 글자) 다름.
- `snap`: 같은 스냅샷에 두 구현을 돌려 `source_audit.json` 바이트, 표준 출력, 종료 코드를 견주고 시간·최대 RSS 를 적습니다.

## 측정

2026-12-09 스냅샷, `--jobs 2`, `/usr/bin/time -f "%e s %M KB"`. 모든 경우 `source_audit.json`·표준 출력·종료 코드가 바이트 단위로 같습니다.

| 입력 | 파일 | 파이썬 | Rust | 결과 |
|---|---|---|---|---|
| (a) 가짜 스냅샷(tests/samples + 깨진 XML 30개, 하위 디렉터리, 숨김·심볼릭 링크 파일, `.XML`, 목록만 있는 유형 등), jobs 1·2 | 46 | | | 불일치 0 (미룬 30개는 파이썬 도우미가 읽음) |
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

## 아직 안 한 것

- `kbuild.py` 연결(다른 에이전트가 통합).
- 다중 바이트 인코딩 선언 파일에서 파이썬과 같은 종료 코드(위 주의).
