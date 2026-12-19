# klaw-ingest

대한민국 법령·행정규칙·자치법규·판례·국세법령정보시스템(NTS) 원문 XML 스냅샷을 수집·감사·파싱하는 Rust 워크스페이스입니다.

## 구성 크레이트 및 스크립트

- [`crates/klaw-fetch`](crates/klaw-fetch/README.md): law.go.kr OpenAPI 93개 타깃 및 국세법령정보시스템(`klaw-fetch-nts`) 병렬 수집기
- [`crates/klaw-xml`](crates/klaw-xml/README.md): 법제처 원문 XML → 조·항·호·목 구조화 AST 파서 및 `klaw.spec.v1.ast` 정규 스트림 방출·검증기 (`klaw_xml` 라이브러리 + `klaw-xml` CLI)
- [`crates/klaw-audit`](crates/klaw-audit/README.md): 스냅샷 원문 XML 입력 범위·무결성 감사기
- [`crates/klaw-bills`](crates/klaw-bills/README.md): 열린국회정보 법률안 수집기 및 `klaw.spec.v1.bill_patch` 개정안 패처 (`M4`)
- [`scripts/fetch`](scripts/fetch/README.md): 스냅샷 전체 수집 진입점 래퍼 (`fetch_all.sh`, `fetch_all_rs.sh`)
- [`docs/design/assembly-bills.md`](docs/design/assembly-bills.md): M4 국회 의안 수집기 및 개정안 패처 설계 문서

## 빠른 시작

```bash
# 전체 검증 (셸 문법 검사 + 워크스페이스 빌드 + 전체 테스트)
bash scripts/check.sh
```

```bash
# 개별 크레이트 빌드
cargo build --locked --release -p klaw-fetch
cargo build --locked --release -p klaw-xml
cargo build --locked --release -p klaw-audit
cargo build --locked --release -p klaw-bills
```

## 문서

- [`SPEC.md`](SPEC.md): 제공/소비 인터페이스 및 불변식
- [`MIGRATION.md`](MIGRATION.md): 모노레포 분할 이관 기록
- [`CONTRIBUTING.md`](CONTRIBUTING.md): 기여 및 검증 절차
- [`AGENTS.md`](AGENTS.md): 에이전트 작업 규칙
