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
sentinel_dir="$(mktemp -d)" || { rm -rf -- "$work"; echo "FAIL sentinel mktemp 실패" >&2; exit 1; }
[ -n "$sentinel_dir" ] && [ -d "$sentinel_dir" ] && [ "$sentinel_dir" != "$work" ] || { rm -rf -- "$work" "$sentinel_dir"; echo "FAIL sentinel mktemp 가 잘못된 경로를 냄" >&2; exit 1; }
cleanup_work() {
  local st=$?
  if ! rm -rf -- "$work" "$sentinel_dir"; then
    echo "FAIL 임시 디렉터리 정리 실패: $work $sentinel_dir" >&2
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
mkdir -p "$work/repo/scripts/fetch" "$work/repo/tests" "$work/home" "$work/fakebin" "$work/tmp"
cp "$repo_src/scripts/check.sh" "$work/repo/scripts/check.sh"
printf '#!/usr/bin/env bash\nexit 0\n' > "$work/repo/scripts/fetch/dummy.sh"
printf '#!/usr/bin/env bash\ncheck_log=%q\n' "$work/check.log" > "$work/repo/tests/test_fetch_wrappers.sh"
cat >> "$work/repo/tests/test_fetch_wrappers.sh" <<'EOS'
[ -z "${CHECK_LOG+x}" ] || printf 'LEAK CHECK_LOG=[%s]\n' "$CHECK_LOG" >> "$check_log"
printf 'WRAPPER OC=[%s] LAW=[%s] ASM=[%s] ASMFILE=[%s]\n' "${KLAW_OC:-}" "${LAW_OC:-}" "${KLAW_ASSEMBLY_KEY:-}" "${KLAW_ASSEMBLY_KEY_FILE:-}" >> "$check_log"
[ "${FAKE_WRAPPER_MODE:-}" = "fail" ] && exit 1
exit 0
EOS
printf '#!/usr/bin/env bash\ncheck_log=%q\n' "$work/check.log" > "$work/repo/tests/test_check_script.sh"
cat >> "$work/repo/tests/test_check_script.sh" <<'EOS'
[ -z "${CHECK_LOG+x}" ] || printf 'LEAK CHECK_LOG=[%s]\n' "$CHECK_LOG" >> "$check_log"
printf 'CHECKTEST OC=[%s] LAW=[%s] ASM=[%s] ASMFILE=[%s]\n' "${KLAW_OC:-}" "${LAW_OC:-}" "${KLAW_ASSEMBLY_KEY:-}" "${KLAW_ASSEMBLY_KEY_FILE:-}" >> "$check_log"
[ "${FAKE_CHECKTEST_MODE:-}" = "fail" ] && exit 1
exit 0
EOS
# 가짜 cargo: 호출·환경을 기록하고 기대 위치에 가짜 klaw-xml 을 만든다.
printf '#!/usr/bin/env bash\ncheck_log=%q\n' "$work/check.log" > "$work/fakebin/cargo"
cat >> "$work/fakebin/cargo" <<'EOS'
[ -z "${CHECK_LOG+x}" ] || printf 'LEAK CHECK_LOG=[%s]\n' "$CHECK_LOG" >> "$check_log"
printf 'CARGO %s OC=[%s] LAW=[%s] ASM=[%s] ASMFILE=[%s]\n' "$*" "${KLAW_OC:-}" "${LAW_OC:-}" "${KLAW_ASSEMBLY_KEY:-}" "${KLAW_ASSEMBLY_KEY_FILE:-}" >> "$check_log"
# 앞 단계 실패 전파 고정용 모드. 이전 정상 실행이 만든 가짜 klaw-xml 이
# 남아 있으므로, cargo 실패를 || true 로 삼키면 스모크까지 진행해
# CHECK OK 가 나와 아래 단언이 실패한다.
[ "${FAKE_CARGO_MODE:-}" = "fail-build" ] && [ "${1:-}" = "build" ] && exit 1
[ "${FAKE_CARGO_MODE:-}" = "fail-test" ] && [ "${1:-}" = "test" ] && exit 1
mkdir -p target/debug
printf '#!/usr/bin/env bash\ncheck_log=%q\n' "$check_log" > target/debug/klaw-xml
cat >> target/debug/klaw-xml <<'EOB'
[ -z "${CHECK_LOG+x}" ] || printf 'LEAK CHECK_LOG=[%s]\n' "$CHECK_LOG" >> "$check_log"
printf 'XML %s OC=[%s] LAW=[%s] ASM=[%s] ASMFILE=[%s]\n' "$*" "${KLAW_OC:-}" "${LAW_OC:-}" "${KLAW_ASSEMBLY_KEY:-}" "${KLAW_ASSEMBLY_KEY_FILE:-}" >> "$check_log"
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
dir_sig_of() {
      local d="$1" raw meta btime
      if raw="$(stat -c '%d:%i:%a|%w' "$d" 2>/dev/null)"; then
        meta="${raw%%|*}"; btime="${raw#*|}"
      elif raw="$(stat -f '%d:%i:%Lp|%B' "$d" 2>/dev/null)"; then
        meta="${raw%%|*}"; btime="${raw#*|}"
      else
        printf 'unknown\n'; return
      fi
      case "$meta" in ""|*[![:digit:]:]*) printf 'unknown\n'; return ;; esac
      case "$btime" in
        ""|"-"|"0"|"-1"|"?") printf 'unknown\n' ;;
        *) printf '%s:%s\n' "$meta" "$btime" ;;
      esac
    }
    out_dir="${out%/*}"
    if [ -n "$out" ] && [ -d "$out_dir" ] && [ ! -L "$out_dir" ]; then
      emit_sig="$(dir_sig_of "$out_dir")"
    else
      emit_sig="non-dir"
    fi
    printf 'XML-DIR %s sig=[%s]\n' "$out_dir" "$emit_sig" >> "$check_log"
    # 입력 XML 존재만으로는 부족하다: 픽스처 전체를 바이트 단위로
    # 정확히 대조한다. 핵심 줄 부분집합 grep 이면 고정되지 않은
    # 래퍼·호 블록을 지우거나 루트 뒤에 쓰레기 줄을 붙여도 통과한다.
    cmp -s - "$input" <<'EOX' || exit 1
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
EOX
    # 신선한 임시 디렉터리여야 한다: 이전 실행의 ast.jsonl 이 남아 있는
    # 재사용 디렉터리면 실패한다.
    [ ! -e "$out" ] || exit 1
    printf 'line1\nline2\n' > "$out" || exit 1
    ;;
  verify-ast)
    if [ "${2:-}" = "-" ]; then
      stdin_joined="$(cat | tr '\n' '|')"
      printf 'XML-STDIN [%s]\n' "$stdin_joined" >> "$check_log"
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
# 가짜 mktemp·rm: 호출을 로그에 남기고 실제 명령으로 위임한다.
# 신선도(경로가 실행마다 다름)만으로는 PID·$RANDOM 파생 예측 가능
# 디렉터리와 mkdir -p 심링크 추종을 막지 못하므로, mktemp -d 호출
# 자체를 행동으로 고정한다. argv 만으로는 부족하다: -du(dry-run) 뒤
# mkdir -p 로 만들거나 decoy mktemp 뒤 PID 디렉터리를 써도 argv
# 검사는 통과하므로, 실제로 만든 경로까지 로그에 남겨 스모크
# 디렉터리와 대조하고 dry-run 토큰은 거부한다. 최종 rm -rf 도 원문
# 줄 고정은 죽은 코드로 우회되고 동등한 변형(rm -rf --, 들여쓰기)을
# 막으므로, 호출 로그와 아래 강제 실패 전파로 실행 자체를 고정한다.
# 강제 실패는 환경변수가 아니라 하네스만 아는 sentinel 파일로 켠다.
# FAKE_*_MODE 환경변수는 check.sh 에 그대로 보여 테스트 인지형
# 분기(그 변수가 있을 때만 최종 rm 실행 등)를 허용한다. sentinel
# 경로는 가짜 스크립트 안에만 박히고 check 환경에는 나타나지
# 않는다. 가짜 스크립트를 직접 읽는 의도적 탐지까지 막지는 못한다.
# 로그 경로도 가짜 스텁 안에 직접 박아 CHECK_LOG 를 check.sh 환경에서
# 제거하고, sentinel 은 $work 밖 별도 임시 디렉터리에 두어 TMPDIR/HOME
# 부모 경로에서도 역산되지 않게 한다(#72 NB-3). 가짜 스크립트를 직접
# 읽는 의도적 탐지까지 막지는 못한다.
real_mktemp="$(command -v mktemp)"
real_rm="$(command -v rm)"
printf '#!/usr/bin/env bash\ncheck_log=%q\nreal_mktemp=%q\nmktemp_fail_sentinel=%q\n' \
  "$work/check.log" "$real_mktemp" "$sentinel_dir/fake-mktemp-fail" > "$work/fakebin/mktemp"
cat >> "$work/fakebin/mktemp" <<'EOS'
if [ -f "$mktemp_fail_sentinel" ]; then
  printf 'MKTEMP %s => fail:\n' "$*" >> "$check_log"
  exit 1
fi
created="$("$real_mktemp" "$@")" || { printf 'MKTEMP %s => fail:\n' "$*" >> "$check_log"; exit 1; }
dir_sig_of() {
  local d="$1" raw meta btime
  if raw="$(stat -c '%d:%i:%a|%w' "$d" 2>/dev/null)"; then
    meta="${raw%%|*}"; btime="${raw#*|}"
  elif raw="$(stat -f '%d:%i:%Lp|%B' "$d" 2>/dev/null)"; then
    meta="${raw%%|*}"; btime="${raw#*|}"
  else
    printf 'unknown\n'; return
  fi
  case "$meta" in ""|*[![:digit:]:]*) printf 'unknown\n'; return ;; esac
  case "$btime" in
    ""|"-"|"0"|"-1"|"?") printf 'unknown\n' ;;
    *) printf '%s:%s\n' "$meta" "$btime" ;;
  esac
}
if [ -n "$created" ] && [ -d "$created" ] && [ ! -L "$created" ]; then
  kind="dir"
  dir_sig="$(dir_sig_of "$created")"
else
  kind="non-dir"
  dir_sig="-"
fi
printf 'MKTEMP %s => %s:%s sig=[%s]\n' "$*" "$kind" "$created" "$dir_sig" >> "$check_log"
printf '%s\n' "$created"
EOS
chmod +x "$work/fakebin/mktemp"
printf '#!/usr/bin/env bash\ncheck_log=%q\nreal_rm=%q\nrm_fail_sentinel=%q\n' \
  "$work/check.log" "$real_rm" "$sentinel_dir/fake-rm-fail" > "$work/fakebin/rm"
cat >> "$work/fakebin/rm" <<'EOS'
dir_sig_of() {
  local d="$1" raw meta btime
  if raw="$(stat -c '%d:%i:%a|%w' "$d" 2>/dev/null)"; then
    meta="${raw%%|*}"; btime="${raw#*|}"
  elif raw="$(stat -f '%d:%i:%Lp|%B' "$d" 2>/dev/null)"; then
    meta="${raw%%|*}"; btime="${raw#*|}"
  else
    printf 'unknown\n'; return
  fi
  case "$meta" in ""|*[![:digit:]:]*) printf 'unknown\n'; return ;; esac
  case "$btime" in
    ""|"-"|"0"|"-1"|"?") printf 'unknown\n' ;;
    *) printf '%s:%s\n' "$meta" "$btime" ;;
  esac
}
rm_target="${@: -1}"
if [ -n "$rm_target" ] && [ -d "$rm_target" ] && [ ! -L "$rm_target" ]; then
  rm_sig="$(dir_sig_of "$rm_target")"
else
  rm_sig="-"
fi
printf 'RM %s\n' "$*" >> "$check_log"
printf 'RM-DIR %s sig=[%s]\n' "$rm_target" "$rm_sig" >> "$check_log"
[ -f "$rm_fail_sentinel" ] && exit 1
exec "$real_rm" "$@"
EOS
chmod +x "$work/fakebin/rm"
: > "$work/check.log"

run_check() { # 추가 환경변수...
  (cd "$work/repo" && env -i PATH="$work/fakebin:$PATH" HOME="$work/home" \
    TMPDIR="$work/tmp" "$@" bash scripts/check.sh 2>&1)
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
  marker_n="$(grep -c "^$marker OC=\[\] LAW=\[\] ASM=\[\] ASMFILE=\[\]$" "$work/check.log" || true)"
  if [ "$marker_n" = "1" ]; then
    pass "check 자식 호출 실행됨·인증키 없음: $marker"
  else
    fail "check 자식 호출 실행됨·인증키 없음: $marker (count=$marker_n, log=$(cat "$work/check.log"))"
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
# mktemp 신선도·정리 고정(INV-03): 스모크 디렉터리는 TMPDIR 아래 새로
# 만들어지고, 성공 뒤에는 남아 있지 않아야 한다. 고정 예측 가능
# 디렉터리로 바꾸면 두 실행의 경로가 같아져 아래 대조가 실패한다.
smoke_dir1="${emit_out%/*}"
case "$smoke_dir1" in
  "$work"/tmp/*)
    if [ ! -e "$smoke_dir1" ]; then
      pass "스모크 임시 디렉터리 TMPDIR 아래·성공 뒤 정리됨"
    else
      fail "스모크 임시 디렉터리 성공 뒤 정리됨 (dir=$smoke_dir1)"
    fi
    ;;
  *) fail "스모크 임시 디렉터리 TMPDIR 아래 (dir=$smoke_dir1)" ;;
esac
if grep -q 'checkkey\|lawkey\|assemblykey\|assembly-key-file' "$work/check.log"; then
  fail "키 export 실행에서 check 자식 프로세스 어디에도 인증키 없음 (log=$(cat "$work/check.log"))"
else
  pass "키 export 실행에서 check 자식 프로세스 어디에도 인증키 없음"
fi
if grep -q '^LEAK ' "$work/check.log"; then
  fail "키 export 실행에서 check 자식 환경에 하네스 CHECK_LOG 미노출 (log=$(cat "$work/check.log"))"
else
  pass "키 export 실행에서 check 자식 환경에 하네스 CHECK_LOG 미노출"
fi
mktemp_sig1="$(sed -n 's/^MKTEMP .* => dir:[^ ]* sig=\[\(.*\)\]$/\1/p' "$work/check.log")"
emit_sig1="$(sed -n 's/^XML-DIR [^ ]* sig=\[\(.*\)\]$/\1/p' "$work/check.log")"
rm_sig1="$(sed -n 's/^RM-DIR [^ ]* sig=\[\(.*\)\]$/\1/p' "$work/check.log")"
if [ -n "$mktemp_sig1" ] && [ "$mktemp_sig1" != "unknown" ] && [ "$mktemp_sig1" != "-" ] && [ "$mktemp_sig1" = "$emit_sig1" ] && [ "$mktemp_sig1" = "$rm_sig1" ]; then
  pass "키 export 실행 스모크 디렉터리 생성 정체성 유지 (삭제 후 mkdir -p 재생성 없음)"
else
  fail "키 export 실행 스모크 디렉터리 생성 정체성 유지 (mktemp_sig=$mktemp_sig1, emit_sig=$emit_sig1, rm_sig=$rm_sig1, log=$(cat "$work/check.log"))"
fi
: > "$work/check.log"
out="$(run_check)"; rc=$?
emit_out2="$(sed -n 's/^XML emit-ast --out \([^ ]*\) .*/\1/p' "$work/check.log")"
smoke_dir2="${emit_out2%/*}"
if [ "$rc" -eq 0 ] && [ -n "$smoke_dir2" ] && [ "$smoke_dir2" != "$smoke_dir1" ]; then
  pass "스모크 임시 디렉터리가 실행마다 새로 만들어짐"
else
  fail "스모크 임시 디렉터리가 실행마다 새로 만들어짐 (rc=$rc, dir1=$smoke_dir1, dir2=$smoke_dir2)"
fi
if [ -n "$smoke_dir2" ] && [ ! -e "$smoke_dir2" ]; then
  pass "두 번째 실행 뒤에도 임시 디렉터리 정리됨"
else
  fail "두 번째 실행 뒤에도 임시 디렉터리 정리됨 (dir=$smoke_dir2)"
fi
# mktemp -d 호출 자체를 고정한다(위 두 번째 실행 로그). 예측 가능
# 디렉터리로 바꾸면 호출이 없어 아래 단언이 실패한다. 만든 경로가
# 스모크 디렉터리와 같아야 하고 dry-run(-u/--dry-run)이면 안 된다:
# -du 뒤 mkdir -p 나 decoy mktemp 뒤 PID 디렉터리는 여기서 걸린다.
# real mktemp 반환 직후(check.sh 로 복귀하기 전) 실제로 비심링크 디렉터리가
# 생성됐는지(dir:<path>) 직접 확인하므로 --dry·-up$TMPDIR 같은 모든
# dry-run 변형과 일반 파일 생성이 argv 정규식 없이 차단된다(#72 NB-1).
mktemp_total="$(grep -c '^MKTEMP ' "$work/check.log" || true)"
mktemp_created="$(sed -n 's/^MKTEMP .* => dir:\([^ ]*\) sig=\[.*\]$/\1/p' "$work/check.log")"
mktemp_sig2="$(sed -n 's/^MKTEMP .* => dir:[^ ]* sig=\[\(.*\)\]$/\1/p' "$work/check.log")"
emit_sig2="$(sed -n 's/^XML-DIR [^ ]* sig=\[\(.*\)\]$/\1/p' "$work/check.log")"
rm_sig2="$(sed -n 's/^RM-DIR [^ ]* sig=\[\(.*\)\]$/\1/p' "$work/check.log")"
if [ "$mktemp_total" = "1" ] && [ -n "$mktemp_created" ] && [ "$mktemp_created" = "$smoke_dir2" ] && [ -n "$mktemp_sig2" ] && [ "$mktemp_sig2" != "unknown" ] && [ "$mktemp_sig2" != "-" ] && [ "$mktemp_sig2" = "$emit_sig2" ] && [ "$mktemp_sig2" = "$rm_sig2" ]; then
  pass "스모크 임시 디렉터리를 mktemp -d 로 만듦 (실제 디렉터리 생성·경로 및 정체성 유지·dry-run/재생성 아님)"
else
  fail "스모크 임시 디렉터리를 mktemp -d 로 만듦 (count=$mktemp_total, created=$mktemp_created, dir=$smoke_dir2, mktemp_sig=$mktemp_sig2, emit_sig=$emit_sig2, rm_sig=$rm_sig2, log=$(cat "$work/check.log"))"
fi
# 최종 rm -rf 는 성공 경로에서 정확히 1회, 스모크 디렉터리를 대상으로,
# 스모크(XML 호출) 뒤에 실행돼야 한다. trap - EXIT 를 빼면 trap 의
# rm 이 두 번째로 찍히고, 최종 rm 을 지우면 trap rm 만 남아도 아래
# 강제 실패 단언이 잡는다. 순서까지 고정하지 않으면 trap 직후 이른
# rm+재생성 뒤 최종 정리를 find -delete 로 바꿔도 통과한다.
rm_total="$(grep -c '^RM ' "$work/check.log" || true)"
rm_line="$(grep -n '^RM ' "$work/check.log" | head -n 1 | cut -d: -f1)"
last_xml_line="$(grep -n '^XML ' "$work/check.log" | tail -n 1 | cut -d: -f1)"
if [ "$rm_total" = "1" ] && { grep -Fqx "RM -rf $smoke_dir2" "$work/check.log" || grep -Fqx "RM -rf -- $smoke_dir2" "$work/check.log"; } && [ -n "$rm_line" ] && [ -n "$last_xml_line" ] && [ "$rm_line" -gt "$last_xml_line" ]; then
  pass "최종 rm -rf 가 스모크 뒤 성공 경로에서 정확히 1회 실행됨"
else
  fail "최종 rm -rf 가 스모크 뒤 성공 경로에서 정확히 1회 실행됨 (count=$rm_total, dir=$smoke_dir2, rm_line=$rm_line, last_xml_line=$last_xml_line, log=$(cat "$work/check.log"))"
fi
if grep -q 'checkkey\|lawkey\|assemblykey\|assembly-key-file' "$work/check.log"; then
  fail "check 자식 프로세스 어디에도 인증키 없음 (log=$(cat "$work/check.log"))"
else
  pass "check 자식 프로세스 어디에도 인증키 없음"
fi
if grep -q '^LEAK ' "$work/check.log"; then
  fail "check 자식 환경에 하네스 CHECK_LOG 미노출 (log=$(cat "$work/check.log"))"
else
  pass "check 자식 환경에 하네스 CHECK_LOG 미노출"
fi

# btime 미지원 파일시스템(stat %w = '-' / %B = '0' 또는 '-1') 음성 대조(#74 nb-1):
# dev:ino:mode:- 끼리 같아서 inode 재사용 + mkdir -m 700 재생성이 공허 통과하지 않고
# unknown 으로 정규화돼 정체성 단언이 거부하는지 고정한다.
nobtime_ok=1
for bad_btime in "-" "" "0" "-1" "?"; do
  cat > "$work/fakebin/stat" <<EOF
#!/usr/bin/env bash
printf '2050:424242:700|%s\n' "$bad_btime"
EOF
  chmod +x "$work/fakebin/stat"
  : > "$work/check.log"
  run_check >/dev/null
  rm -f "$work/fakebin/stat"
  nb_mk_sig="$(sed -n 's/^MKTEMP .* => dir:[^ ]* sig=\[\(.*\)\]$/\1/p' "$work/check.log")"
  nb_em_sig="$(sed -n 's/^XML-DIR [^ ]* sig=\[\(.*\)\]$/\1/p' "$work/check.log")"
  nb_rm_sig="$(sed -n 's/^RM-DIR [^ ]* sig=\[\(.*\)\]$/\1/p' "$work/check.log")"
  if [ "$nb_mk_sig" != "unknown" ] || [ "$nb_em_sig" != "unknown" ] || [ "$nb_rm_sig" != "unknown" ]; then
    nobtime_ok=0
    fail "btime 미지원($bad_btime) 서명 unknown 거부 (mk=$nb_mk_sig, em=$nb_em_sig, rm=$nb_rm_sig)"
  fi
done
if [ "$nobtime_ok" -eq 1 ]; then
  pass "btime 미지원(-/빈값/0/-1/?) 서명 unknown 정규화·공허 일치 차단"
fi

# mktemp 실패를 고정 fallback 디렉터리로 삼키면 안 되고, mktemp 성공 전에
# 이른 EXIT trap 이 등록돼 빈 경로 rm 이 실행돼서도 안 된다(#72 NB-2).
: > "$work/check.log"
: > "$sentinel_dir/fake-mktemp-fail"
out="$(run_check)"; rc=$?
rm -f "$sentinel_dir/fake-mktemp-fail"
case "$out" in
  *"CHECK OK"*) fail "mktemp 실패 전파 (rc=$rc, out=$out)" ;;
  *)
    if [ "$rc" -ne 0 ] && [ "$(grep -c '^MKTEMP ' "$work/check.log" || true)" = "1" ] && grep -Eq '^MKTEMP( [^ ]+)* (-[a-zA-Z]*d[a-zA-Z]*|--di[a-zA-Z]*)( [^ ]+)* => fail:$' "$work/check.log" && ! grep -Eq '^MKTEMP( [^ ]+)* (-[a-zA-Z]*u[^ ]*|--dr[^ ]*)( [^ ]+)* =>' "$work/check.log" && ! grep -q '^XML ' "$work/check.log" && ! grep -q '^RM ' "$work/check.log"; then
      pass "mktemp 실패 전파 (고정 fallback·이른 trap rm 없음)"
    else
      fail "mktemp 실패 전파 (rc=$rc, out=$out, log=$(cat "$work/check.log"))"
    fi
    ;;
esac
# 최종 rm -rf 실행 자체를 행동으로 고정한다. rm 실패를 강제하면 성공
# 경로의 최종 rm 이 set -e 로 check 를 실패시켜야 한다. 최종 rm 이
# 죽은 코드이고 trap 만 정리하면 trap 의 rm 실패는 종료 코드를 바꾸지
# 않아 CHECK OK 가 나와 아래 단언이 실패한다. rm -rf -- 나 들여쓰기
# 같은 동등 변형은 가짜 rm 을 그대로 거치므로 통과한다. 스모크 3건이
# 모두 돈 뒤 실제 스모크 디렉터리를 대상으로 rm 이 실패해 그 디렉터리가
# 그대로 남아 있어야 한다(앞선 find -delete 우회 차단, #72 NB-2).
: > "$work/check.log"
: > "$sentinel_dir/fake-rm-fail"
out="$(run_check)"; rc=$?
rm -f "$sentinel_dir/fake-rm-fail"
rm_fail_dir="$(sed -n 's/^XML emit-ast --out \([^ ]*\)\/ast\.jsonl .*/\1/p' "$work/check.log")"
rm_fail_xml_total="$(grep -c '^XML ' "$work/check.log" || true)"
rm_fail_rm_line="$(grep -n '^RM ' "$work/check.log" | head -n 1 | cut -d: -f1)"
rm_fail_last_xml_line="$(grep -n '^XML ' "$work/check.log" | tail -n 1 | cut -d: -f1)"
case "$out" in
  *"CHECK OK"*) fail "최종 rm -rf 실패 전파 (rc=$rc, out=$out)" ;;
  *)
    if [ "$rc" -ne 0 ] && [ "$rm_fail_xml_total" = "3" ] && [ -n "$rm_fail_dir" ] && [ -d "$rm_fail_dir" ] && { grep -Fqx "RM -rf $rm_fail_dir" "$work/check.log" || grep -Fqx "RM -rf -- $rm_fail_dir" "$work/check.log"; } && [ -n "$rm_fail_rm_line" ] && [ -n "$rm_fail_last_xml_line" ] && [ "$rm_fail_rm_line" -gt "$rm_fail_last_xml_line" ]; then
      pass "최종 rm -rf 실패 전파"
    else
      fail "최종 rm -rf 실패 전파 (rc=$rc, xml_count=$rm_fail_xml_total, dir=$rm_fail_dir, out=$out, log=$(cat "$work/check.log"))"
    fi
    ;;
esac
# 강제 실패로 남은 스모크 디렉터리는 하네스가 직접 정리한다.
case "$rm_fail_dir" in
  "$work"/tmp/*) rm -rf -- "$rm_fail_dir" ;;
esac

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
      fail_dir="$(sed -n 's/^XML emit-ast --out \([^ ]*\)\/ast\.jsonl .*/\1/p' "$work/check.log")"
      if [ "$rc" -ne 0 ] && grep -q "$must" "$work/check.log" && { [ -z "$must_not" ] || ! grep -q "$must_not" "$work/check.log"; } && [ -n "$fail_dir" ] && [ ! -e "$fail_dir" ]; then
        pass "스모크 실패 전파: $label"
      else
        fail "스모크 실패 전파·실패 뒤 정리: $label (rc=$rc, out=$out, fail_dir=$fail_dir, log=$(cat "$work/check.log"))"
      fi
      ;;
  esac
done <<'EOF'
emit-ast 실패|fail-emit|^XML emit-ast |^XML verify-ast 
verify-ast 파일 실패|fail-verify-file|^XML verify-ast [^ ]*/ast\.jsonl |^XML verify-ast - 
절단 스트림 수락|accept-truncated|^XML verify-ast - |
EOF

# 공허 통과 방지(INV-03): 스모크 앞 단계(자식 시험 2종·cargo build/test)의
# 실패 전파도 고정한다. 각 단계에 실패를 강제하면 check 가 그 지점에서
# 멈춰야 한다. 어느 단계에 || true 를 붙이면 뒤 단계가 실행되고
# CHECK OK 까지 나와 아래 단언이 실패한다.
while IFS='|' read -r label assignment must must_not; do
  : > "$work/check.log"
  out="$(run_check "$assignment")"; rc=$?
  case "$out" in
    *"CHECK OK"*) fail "앞 단계 실패 전파: $label (rc=$rc, out=$out)" ;;
    *)
      if [ "$rc" -ne 0 ] && grep -Eq "$must" "$work/check.log" && ! grep -Eq "$must_not" "$work/check.log"; then
        pass "앞 단계 실패 전파: $label"
      else
        fail "앞 단계 실패 전파: $label (rc=$rc, out=$out, log=$(cat "$work/check.log"))"
      fi
      ;;
  esac
done <<'EOF'
test_fetch_wrappers 실패|FAKE_WRAPPER_MODE=fail|^WRAPPER |^(CHECKTEST|CARGO|XML)[ ]
test_check_script 실패|FAKE_CHECKTEST_MODE=fail|^CHECKTEST |^(CARGO|XML)[ ]
cargo build 실패|FAKE_CARGO_MODE=fail-build|^CARGO build |^(CARGO test|XML)[ ]
cargo test 실패|FAKE_CARGO_MODE=fail-test|^CARGO test |^XML[ ]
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
