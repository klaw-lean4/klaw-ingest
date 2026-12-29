#!/usr/bin/env bash
# scripts/check.sh 환경 경계 시험 (#14 후속). 가짜 저장소·가짜 cargo·가짜
# klaw-xml 로, 개발자 셸에 export 된 인증키(KLAW_OC/LAW_OC,
# KLAW_ASSEMBLY_KEY/KLAW_ASSEMBLY_KEY_FILE)가 check 의
# cargo build/test 를 비롯한 어떤 자식 프로세스에도 닿지 않는지 확인한다.
# 네트워크·실제 빌드는 쓰지 않는다.
set -u

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
repo_src="$(cd "$here/.." && pwd -P)"
work="$(mktemp -d)" || { echo "FAIL mktemp 실패" >&2; exit 1; }
[ -n "$work" ] && [ -d "$work" ] || { echo "FAIL mktemp 가 빈 경로를 냄" >&2; exit 1; }
cleanup_work() {
  local st=$?
  if ! rm -rf -- "$work"; then
    echo "FAIL 임시 디렉터리 정리 실패: $work" >&2
    [ "$st" -eq 0 ] && st=1
  fi
  exit "$st"
}
trap cleanup_work EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP

failures=0
pass() { printf 'ok - %s\n' "$1"; }
fail() { printf 'FAIL - %s\n' "$1" >&2; failures=$((failures + 1)); }

# 가짜 저장소: 실제 check.sh 사본 + 자식 시험 스텁 + 가짜 cargo.
# check.sh 가 부르는 tests/*.sh 는 전부 스텁으로 둔다(재귀 방지). check.sh 에
# 새 시험 호출이 생기면 여기에 스텁을 추가해야 한다.
mkdir -p "$work/repo/scripts/fetch" "$work/repo/tests" "$work/home" "$work/fakebin"
cp "$repo_src/scripts/check.sh" "$work/repo/scripts/check.sh"
printf '#!/usr/bin/env bash\nexit 0\n' > "$work/repo/scripts/fetch/dummy.sh"
cat > "$work/repo/tests/test_fetch_wrappers.sh" <<'EOS'
#!/usr/bin/env bash
printf 'WRAPPER OC=[%s] LAW=[%s] ASM=[%s] ASMFILE=[%s]\n' "${KLAW_OC:-}" "${LAW_OC:-}" "${KLAW_ASSEMBLY_KEY:-}" "${KLAW_ASSEMBLY_KEY_FILE:-}" >> "$CHECK_LOG"
EOS
cat > "$work/repo/tests/test_check_script.sh" <<'EOS'
#!/usr/bin/env bash
printf 'CHECKTEST OC=[%s] LAW=[%s] ASM=[%s] ASMFILE=[%s]\n' "${KLAW_OC:-}" "${LAW_OC:-}" "${KLAW_ASSEMBLY_KEY:-}" "${KLAW_ASSEMBLY_KEY_FILE:-}" >> "$CHECK_LOG"
EOS
# 가짜 cargo: 호출·환경을 기록하고 기대 위치에 가짜 klaw-xml 을 만든다.
cat > "$work/fakebin/cargo" <<'EOS'
#!/usr/bin/env bash
printf 'CARGO %s OC=[%s] LAW=[%s] ASM=[%s] ASMFILE=[%s]\n' "$*" "${KLAW_OC:-}" "${LAW_OC:-}" "${KLAW_ASSEMBLY_KEY:-}" "${KLAW_ASSEMBLY_KEY_FILE:-}" >> "$CHECK_LOG"
mkdir -p target/debug
cat > target/debug/klaw-xml <<'EOB'
#!/usr/bin/env bash
printf 'XML %s OC=[%s] LAW=[%s] ASM=[%s] ASMFILE=[%s]\n' "$*" "${KLAW_OC:-}" "${LAW_OC:-}" "${KLAW_ASSEMBLY_KEY:-}" "${KLAW_ASSEMBLY_KEY_FILE:-}" >> "$CHECK_LOG"
case "${1:-}" in
  emit-ast)
    out=""; prev=""
    for a in "$@"; do [ "$prev" = "--out" ] && out="$a"; prev="$a"; done
    printf 'line1\nline2\n' > "$out"
    ;;
  verify-ast)
    if [ "${2:-}" = "-" ]; then cat >/dev/null; exit 1; fi
    ;;
esac
exit 0
EOB
chmod +x target/debug/klaw-xml
EOS
chmod +x "$work/fakebin/cargo"
: > "$work/check.log"

run_check() { # 추가 환경변수...
  (cd "$work/repo" && env -i PATH="$work/fakebin:$PATH" HOME="$work/home" \
    CHECK_LOG="$work/check.log" "$@" bash scripts/check.sh 2>&1)
}

# 양성 대조: 키가 없는 평소 환경에서는 check 가 그대로 통과한다.
out="$(run_check)"; rc=$?
if [ "$rc" -eq 0 ]; then pass "키 없는 환경 check 통과"; else fail "키 없는 환경 check 통과 (rc=$rc, out=$out)"; fi
case "$out" in *"CHECK OK"*) pass "키 없는 환경 CHECK OK" ;; *) fail "키 없는 환경 CHECK OK (out=$out)" ;; esac

# 음성 대조: 셸에 export 된 키가 cargo build/test 등 자식에 닿지 않는다.
: > "$work/check.log"
rm -rf "$work/repo/target"
out="$(run_check KLAW_OC=checkkey LAW_OC=lawkey KLAW_ASSEMBLY_KEY=assemblykey KLAW_ASSEMBLY_KEY_FILE=assembly-key-file)"; rc=$?
if [ "$rc" -eq 0 ]; then pass "키 export 환경 check 통과"; else fail "키 export 환경 check 통과 (rc=$rc, out=$out)"; fi
case "$out" in *"CHECK OK"*) pass "키 export 환경 CHECK OK" ;; *) fail "키 export 환경 CHECK OK (out=$out)" ;; esac
if grep -q '^CARGO build --locked --workspace OC=\[\] LAW=\[\] ASM=\[\] ASMFILE=\[\]$' "$work/check.log"; then
  pass "cargo build 환경에 인증키 없음"
else
  fail "cargo build 환경에 인증키 없음 (log=$(cat "$work/check.log"))"
fi
if grep -q '^CARGO test --locked --workspace OC=\[\] LAW=\[\] ASM=\[\] ASMFILE=\[\]$' "$work/check.log"; then
  pass "cargo test 환경에 인증키 없음"
else
  fail "cargo test 환경에 인증키 없음 (log=$(cat "$work/check.log"))"
fi
# 공허 통과 방지(INV-03): 자식 시험·스모크 호출이 실제로 실행됐는지 고정한다.
# check.sh 에서 호출 줄을 지우면 아래 단언이 실패해야 한다.
for marker in WRAPPER CHECKTEST XML; do
  if grep -q "^$marker " "$work/check.log"; then
    pass "check 자식 호출 실행됨: $marker"
  else
    fail "check 자식 호출 실행됨: $marker (log=$(cat "$work/check.log"))"
  fi
done
if grep -q 'checkkey\|lawkey\|assemblykey\|assembly-key-file' "$work/check.log"; then
  fail "check 자식 프로세스 어디에도 인증키 없음 (log=$(cat "$work/check.log"))"
else
  pass "check 자식 프로세스 어디에도 인증키 없음"
fi

if [ "$failures" -ne 0 ]; then
  echo "CHECK SCRIPT TESTS FAILED ($failures)" >&2
  exit 1
fi
echo "CHECK SCRIPT TESTS OK"
