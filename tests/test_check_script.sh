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
    # 실패 전파 고정용 모드: FAKE_XML_MODE 로 각 스모크의 실패/수락을
    # 강제해, check 가 그 결과를 삼키지 않는지 행동으로 확인한다.
    [ "${FAKE_XML_MODE:-}" = "fail-emit" ] && exit 1
    out=""; prev=""
    for a in "$@"; do [ "$prev" = "--out" ] && out="$a"; prev="$a"; done
    input="${@: -1}"
    # 입력 XML 이 실제로 있어야 하고 출력 파일이 실제로 써져야 한다.
    # 경로를 다른 디렉터리로 바꾸는 변형이 여기서 걸린다.
    [ -f "$input" ] || exit 1
    printf 'line1\nline2\n' > "$out" || exit 1
    ;;
  verify-ast)
    if [ "${2:-}" = "-" ]; then
      stdin_joined="$(cat | tr '\n' '|')"
      printf 'XML-STDIN [%s]\n' "$stdin_joined" >> "$CHECK_LOG"
      [ "${FAKE_XML_MODE:-}" = "accept-truncated" ] && exit 0
      # 절단 스트림(첫 줄만)일 때만 실패한다. 빈 입력(head -n 0)이나
      # 전체 파일이 오면 성공으로 답하므로, check 의 오류 분기가
      # 발동해 양의 대조가 실패한다. stdin 내용 자체도 로그로 고정한다.
      [ "$stdin_joined" = "line1|" ] && exit 1
      exit 0
    fi
    [ "${FAKE_XML_MODE:-}" = "fail-verify-file" ] && exit 1
    # emit 이 쓴 파일이 그대로 와야 한다. 다른 디렉터리의 ast.jsonl 이나
    # 없는 파일을 가리키면 실패한다.
    [ -f "${2:-}" ] || exit 1
    [ "$(wc -l < "$2")" = "2" ] || exit 1
    grep -qx 'line1' "$2" || exit 1
    grep -qx 'line2' "$2" || exit 1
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
for marker in WRAPPER CHECKTEST; do
  if grep -q "^$marker " "$work/check.log"; then
    pass "check 자식 호출 실행됨: $marker"
  else
    fail "check 자식 호출 실행됨: $marker (log=$(cat "$work/check.log"))"
  fi
done
# klaw-xml 스모크는 마커 존재만으로는 부족하다: 세 호출 중 하나를 지워도
# 나머지 XML 줄이 남아 통과하므로, 인자 3종을 각각 정확히 1회로 고정하고
# 전체 XML 호출 수도 3회로 고정한다. 스모크를 추가·삭제하면 여기도 갱신한다.
xml_total="$(grep -c '^XML ' "$work/check.log" || true)"
if [ "$xml_total" = "3" ]; then
  pass "klaw-xml 스모크 호출 정확히 3회"
else
  fail "klaw-xml 스모크 호출 정확히 3회 (count=$xml_total, log=$(cat "$work/check.log"))"
fi
while IFS='|' read -r label pattern; do
  n="$(grep -c "$pattern" "$work/check.log" || true)"
  if [ "$n" = "1" ]; then
    pass "klaw-xml 스모크 실행됨: $label"
  else
    fail "klaw-xml 스모크 실행됨: $label (count=$n, log=$(cat "$work/check.log"))"
  fi
done <<'EOF'
emit-ast|^XML emit-ast --out [^ ]*/ast\.jsonl [^ ]*/253527\.xml OC=\[\] LAW=\[\] ASM=\[\] ASMFILE=\[\]$
verify-ast 파일|^XML verify-ast [^ ]*/ast\.jsonl OC=\[\] LAW=\[\] ASM=\[\] ASMFILE=\[\]$
verify-ast 절단 스트림 음성 대조|^XML verify-ast - OC=\[\] LAW=\[\] ASM=\[\] ASMFILE=\[\]$
EOF
# 경로 와일드카드만으로는 세 경로가 같은 TMP_DIR 인지 고정되지 않는다.
# emit 출력과 verify 대상이 같은 파일이고, 입력 XML 도 같은 디렉터리에
# 있는지 로그에서 뽑아 대조한다. 빈 추출끼리의 동등 비교로 공허하게
# 통과하지 않도록 비어 있지 않음도 함께 요구한다(INV-03).
emit_out="$(sed -n 's/^XML emit-ast --out \([^ ]*\) .*/\1/p' "$work/check.log")"
emit_in="$(sed -n 's/^XML emit-ast --out [^ ]* \([^ ]*\) OC=.*/\1/p' "$work/check.log")"
verify_path="$(sed -n 's/^XML verify-ast \([^ ]*\/ast\.jsonl\) OC=.*/\1/p' "$work/check.log")"
if [ -n "$emit_out" ] && [ "$emit_out" = "$verify_path" ] && [ "${emit_out##*/}" = "ast.jsonl" ]; then
  pass "emit 출력과 verify 대상이 같은 ast.jsonl"
else
  fail "emit 출력과 verify 대상이 같은 ast.jsonl (emit_out=$emit_out, verify_path=$verify_path)"
fi
if [ -n "$emit_in" ] && [ "${emit_out%/*}" = "${emit_in%/*}" ] && [ "${emit_in##*/}" = "253527.xml" ]; then
  pass "입력 XML 과 ast.jsonl 이 같은 디렉터리"
else
  fail "입력 XML 과 ast.jsonl 이 같은 디렉터리 (emit_out=$emit_out, emit_in=$emit_in)"
fi
# 절단 스트림 음성 대조는 stdin 이 정확히 첫 줄 하나일 때만 성립한다.
if grep -qx 'XML-STDIN \[line1|\]' "$work/check.log"; then
  pass "절단 스트림 stdin 이 첫 줄 하나"
else
  fail "절단 스트림 stdin 이 첫 줄 하나 (log=$(cat "$work/check.log"))"
fi
if grep -q 'checkkey\|lawkey\|assemblykey\|assembly-key-file' "$work/check.log"; then
  fail "check 자식 프로세스 어디에도 인증키 없음 (log=$(cat "$work/check.log"))"
else
  pass "check 자식 프로세스 어디에도 인증키 없음"
fi

# 공허 통과 방지(INV-03): 호출 존재만으로는 실패 전파가 고정되지 않는다.
# 각 스모크에 실패(절단 대조는 반대로 수락)를 강제하면 check 가 실패해야
# 한다. verify-ast 파일에 || true 를 붙이거나, 절단 블록을 || true 로
# 바꾸거나, 절단 오류 분기를 지우면 check 가 통과해 아래 단언이 실패한다.
# 실패 지점에서 멈추는지도 함께 본다: 강제 실패한 호출 뒤의 스모크는
# 실행되지 않아야 한다.
while IFS='|' read -r label mode must must_not; do
  : > "$work/check.log"
  out="$(run_check FAKE_XML_MODE="$mode")"; rc=$?
  case "$out" in
    *"CHECK OK"*) fail "스모크 실패 전파: $label (rc=$rc, out=$out)" ;;
    *)
      if [ "$rc" -ne 0 ] && grep -q "$must" "$work/check.log" && { [ -z "$must_not" ] || ! grep -q "$must_not" "$work/check.log"; }; then
        pass "스모크 실패 전파: $label"
      else
        fail "스모크 실패 전파: $label (rc=$rc, out=$out, log=$(cat "$work/check.log"))"
      fi
      ;;
  esac
done <<'EOF'
emit-ast 실패|fail-emit|^XML emit-ast |^XML verify-ast 
verify-ast 파일 실패|fail-verify-file|^XML verify-ast [^ ]*/ast\.jsonl |^XML verify-ast - 
절단 스트림 수락|accept-truncated|^XML verify-ast - |
EOF

# 공허 통과 방지(INV-03): bash -n 구문 검사 루프도 고정한다. 루프의 글롭
# 3종(scripts/*.sh, scripts/fetch/*.sh, tests/*.sh) 각각에 구문 오류 파일을
# 심으면 check 가 실패해야 한다. 루프를 지우거나 글롭을 좁히면 그 파일이
# 검사되지 않아 check 가 통과하므로 아래 단언이 실패한다. 심은 파일은
# 실행되지 않는 위치라 구문 검사만이 실패 원인이 된다.
# 각 글롭의 정렬 첫 파일(aaa_)과 마지막 파일(zzz_) 양쪽에 번갈아 심는다.
# 첫 파일에만 심으면 글롭별 루프에서 첫 파일 뒤 break 하는 축소가, 마지막
# 파일에만 심으면 마지막 파일만 검사하는 축소가 살아남는다.
for broken in scripts/aaa_broken_syntax.sh scripts/zzz_broken_syntax.sh \
  scripts/fetch/aaa_broken_syntax.sh scripts/fetch/zzz_broken_syntax.sh \
  tests/aaa_broken_syntax.sh tests/zzz_broken_syntax.sh; do
  printf 'if then\n' > "$work/repo/$broken"
  out="$(run_check)"; rc=$?
  rm -f "$work/repo/$broken"
  case "$out" in
    *"CHECK OK"*) fail "구문 오류 파일에서 check 실패: $broken (rc=$rc, out=$out)" ;;
    *)
      if [ "$rc" -ne 0 ]; then
        pass "구문 오류 파일에서 check 실패: $broken"
      else
        fail "구문 오류 파일에서 check 실패: $broken (rc=$rc, out=$out)"
      fi
      ;;
  esac
done

if [ "$failures" -ne 0 ]; then
  echo "CHECK SCRIPT TESTS FAILED ($failures)" >&2
  exit 1
fi
echo "CHECK SCRIPT TESTS OK"
