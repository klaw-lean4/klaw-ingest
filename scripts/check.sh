#!/usr/bin/env bash
set -euo pipefail

# check 는 인증키가 필요 없다. 개발자 셸에 export 된 키가 cargo build/test
# (빌드 스크립트·proc-macro·시험 바이너리)를 비롯한 자식 프로세스에
# 상속되지 않게 여기서 지운다(#14). 수집 실행은 fetch 래퍼·klaw-bills 가
# 따로 받는다.
unset KLAW_OC LAW_OC KLAW_ASSEMBLY_KEY KLAW_ASSEMBLY_KEY_FILE

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"
cd "$repo_root"

for sh_file in scripts/*.sh scripts/fetch/*.sh tests/*.sh; do
  bash -n "$sh_file"
done

bash tests/test_fetch_wrappers.sh
bash tests/test_check_script.sh

cargo build --locked --workspace
cargo test --locked --workspace

TARGET_DIR="${CARGO_TARGET_DIR:-$repo_root/target}"
KLAW_XML_BIN="$TARGET_DIR/debug/klaw-xml"
if [[ ! -x "$KLAW_XML_BIN" ]]; then
  echo "ERROR: klaw-xml binary not found at $KLAW_XML_BIN" >&2
  exit 1
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT
cat > "$TMP_DIR/253527.xml" <<'XML'
<법령>
  <기본정보>
    <법령ID>001706</법령ID>
    <법령명_한글>예시법</법령명_한글>
    <법종구분>대통령령</법종구분>
    <시행일자>20260101</시행일자>
  </기본정보>
  <조문>
    <조문단위>
      <조문번호>1</조문번호>
      <조문여부>조문</조문여부>
      <조문제목>정의</조문제목>
      <조문내용>제1조(정의) 용어의 뜻은 다음 각 호와 같다.</조문내용>
      <호>
        <호번호>1.</호번호>
        <호내용>1. 첫째 용어</호내용>
      </호>
    </조문단위>
  </조문>
</법령>
XML

"$KLAW_XML_BIN" emit-ast --out "$TMP_DIR/ast.jsonl" "$TMP_DIR/253527.xml" >/dev/null
"$KLAW_XML_BIN" verify-ast "$TMP_DIR/ast.jsonl" >/dev/null

if head -n 1 "$TMP_DIR/ast.jsonl" | "$KLAW_XML_BIN" verify-ast - >/dev/null 2>&1; then
  echo "ERROR: truncated klaw.spec.v1.ast stream unexpectedly exited 0" >&2
  exit 1
fi

rm -rf "$TMP_DIR"
trap - EXIT

echo "CHECK OK"
