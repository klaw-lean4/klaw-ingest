# klaw-bills — 국회 의안 수집기 및 `klaw.spec.v1.bill_patch` 패처

열린국회정보 OpenAPI(`nzmimeepazxkubdpn`)에서 법률안 목록·요약을 수집하고, 개정법률안 본문(본칙 및 부칙 타법개정 포함)을 결정적으로 파싱해 `klaw-spec@v0.1.0` 정규 `klaw.spec.v1.bill_patch` JSONL 스트림을 방출하는 순수 Rust 크레이트입니다 (`M4` 의안 파이프라인).

상세 설계는 [`../../docs/design/assembly-bills.md`](../../docs/design/assembly-bills.md) 및 [`../../SPEC.md`](../../SPEC.md)를 참조하세요.

## 주요 모듈

| 모듈 | 역할 |
|---|---|
| `src/auth.rs` (`AssemblyApiKey`) | 열린국회정보 API 인증키 로드, `Debug`/`Display` 자동 마스킹(`AssemblyApiKey([REDACTED])`) 및 오류 메시지 내 원문 키 치환(`redact_text`) |
| `src/client.rs` (`OpenAssemblyClient`, `BillQuery`) | 열린국회정보 REST 응답 파싱, 결과 코드 검증 및 페이지네이션 조회 |
| `src/patcher.rs` (`build_all_legislative_patches`, `write_bill_patch_jsonl`) | 일부개정법률안 본칙 및 부칙 타법개정 문언을 구조화된 개정 연산(`InsertUnit`, `DeleteUnit`, `ReplaceSpan`, `RenumberUnit`, `TransitionalCondition`; 부칙 타법개정은 피개정 법령별 `LegislativePatch::PartialAmendOp` 패치로 방출) 및 보존 등식(`Conservation`) 헤더가 붙은 `klaw.spec.v1.bill_patch` JSONL로 변환 |
| `src/crosscheck.rs` | 수집 의안 메타데이터와 패치 추출 결과 간 정합성 대조 |

## 빌드 및 사용법

```bash
# 빌드 및 오프라인 픽스처 단위·통합 시험
cargo build --locked --release -p klaw-bills
cargo test --locked -p klaw-bills

# 1) 오프라인 OpenAPI JSON 픽스처 파싱 검증 (네트워크 불필요)
target/release/klaw-bills parse-fixture \
  --openapi-json crates/klaw-bills/tests/fixtures/assembly/openapi_sample.json

# 2) 오프라인 개정안 본문 → klaw.spec.v1.bill_patch JSONL 방출
target/release/klaw-bills parse-fixture \
  --bill-text crates/klaw-bills/tests/fixtures/assembly/partial_amend_sample.txt \
  --bill-name "예시법률 일부개정법률안" \
  --doc-raw-id 001706 \
  --doc-mst 253527 \
  --eff-date 2026-01-01 \
  --out /tmp/bill_patch.jsonl

# 3) 열린국회정보 OpenAPI 실시간 조회 (인증키 필요)
KLAW_ASSEMBLY_KEY=<인증키> target/release/klaw-bills fetch \
  --age 22 --page-index 1 --page-size 20 --out /tmp/bills_page1.json
```

`--out`을 생략하면 표준 출력으로 기록합니다. `parse-fixture`는 `--openapi-json` 또는 `--bill-text` 중 하나를 반드시 받아야 하며 둘 다 없으면 비-0 종료 코드로 실패합니다(`INV-03`).

## 환경변수

`parse-fixture` 및 `cargo test`·`bash scripts/check.sh`는 네트워크와 환경변수 없이 100% 오프라인으로 동작합니다. 실시간 `fetch` 하위 명령만 아래 우선순위로 인증키를 읽습니다.

| 우선순위 | 환경변수 / 옵션 | 설명 |
|---:|---|---|
| 1 | `KLAW_ASSEMBLY_KEY` | 열린국회정보 OpenAPI 인증키 문자열 직접 지정 (앞뒤 공백·개행 제거 후 빈 값이면 `EmptyKey` 오류) |
| 2 | `--key-file <PATH>` | 인증키가 저장된 로컬 파일 경로 |
| 3 | `KLAW_ASSEMBLY_KEY_FILE` | `--key-file` 미지정 시 사용할 인증키 파일 경로 환경변수 |

## 검증

```bash
cargo test --locked -p klaw-bills
bash scripts/check.sh
```
