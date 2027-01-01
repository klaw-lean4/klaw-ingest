#!/usr/bin/env bash
# scripts/fetch 래퍼 경계 시험 (klaw-lean4/klaw-lean4#834, #993에서 이관). 가짜 저장소·가짜 cargo·가짜 바이너리로
# 링크 순환, cargo 설정 표기, 빌드 환경 변수, 신선도, 인증키, 타깃 중복,
# 모르는 옵션, BSD date 폴백을 확인한다. 네트워크·실제 빌드는 쓰지 않는다.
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
passes=0
pass() { passes=$((passes + 1)); printf 'ok - %s\n' "$1"; }
fail() { printf 'FAIL - %s\n' "$1" >&2; failures=$((failures + 1)); }
skip() { printf 'skip - %s\n' "$1"; }

# 가짜 저장소: 래퍼 두 개와 최소 소스, 가짜 바이너리.
make_repo() {
  rm -rf "$work/repo" "$work/home" "$work/cargo-home" "$work/fakebin"
  mkdir -p "$work/repo/scripts/fetch" "$work/repo/crates/klaw-fetch/src" \
    "$work/repo/target/release" "$work/home" "$work/cargo-home" "$work/fakebin"
  cp "$repo_src/scripts/fetch/fetch_all.sh" "$repo_src/scripts/fetch/fetch_all_rs.sh" \
    "$work/repo/scripts/fetch/"
  printf '[workspace]\n' > "$work/repo/Cargo.toml"
  printf '[package]\nname = "klaw-fetch"\n' > "$work/repo/crates/klaw-fetch/Cargo.toml"
  printf 'fn main() {}\n' > "$work/repo/crates/klaw-fetch/src/main.rs"
  cat > "$work/repo/target/release/klaw-fetch" <<'EOS'
#!/usr/bin/env bash
printf 'BIN'
for a in "$@"; do printf ' [%s]' "$a"; done
printf ' OC=[%s] LAW=[%s]\n' "${KLAW_OC:-}" "${LAW_OC:-}"
EOS
  chmod +x "$work/repo/target/release/klaw-fetch"
  # 소스는 바이너리보다 확실히 옛날로 둔다.
  touch -t 202001010000 "$work/repo/Cargo.toml" \
    "$work/repo/crates/klaw-fetch/Cargo.toml" "$work/repo/crates/klaw-fetch/src/main.rs" \
    "$work/repo/crates/klaw-fetch/src"
  touch -t 202101010000 "$work/repo/target/release/klaw-fetch"
  # 가짜 cargo: 호출을 기록하고 기대 위치에 가짜 바이너리를 만든다.
  cat > "$work/fakebin/cargo" <<'EOS'
#!/usr/bin/env bash
printf 'CARGO %s OC=[%s] LAW=[%s]\n' "$*" "${KLAW_OC:-}" "${LAW_OC:-}" >> "$CARGO_LOG"
manifest=""
prev=""
for a in "$@"; do
  [ "$prev" = "--manifest-path" ] && manifest="$a"
  prev="$a"
done
root="$(dirname "$manifest")"
td="${CARGO_TARGET_DIR:-$root/target}"
case "$td" in /*) ;; *) td="$PWD/$td" ;; esac
if [ -n "${CARGO_BUILD_TARGET:-}" ]; then
  td="$td/$CARGO_BUILD_TARGET"
fi
mkdir -p "$td/release"
cat > "$td/release/klaw-fetch" <<'EOB'
#!/usr/bin/env bash
printf 'BIN'
for a in "$@"; do printf ' [%s]' "$a"; done
printf ' OC=[%s] LAW=[%s]\n' "${KLAW_OC:-}" "${LAW_OC:-}"
EOB
chmod +x "$td/release/klaw-fetch"
EOS
  chmod +x "$work/fakebin/cargo"
  : > "$work/cargo.log"
}

out=""
rc=0
expect_rc() { # 이름 기대(0|nonzero)
  if [ "$2" = "0" ] && [ "$rc" -eq 0 ]; then pass "$1";
  elif [ "$2" = "nonzero" ] && [ "$rc" -ne 0 ]; then pass "$1";
  else fail "$1 (rc=$rc, out=$out)"; fi
}
expect_contains() { # 이름 부분문자열
  case "$out" in *"$2"*) pass "$1" ;; *) fail "$1 (out=$out)" ;; esac
}
expect_not_contains() {
  case "$out" in *"$2"*) fail "$1 (out=$out)" ;; *) pass "$1" ;; esac
}

rs="$work/repo/scripts/fetch/fetch_all_rs.sh"
all="$work/repo/scripts/fetch/fetch_all.sh"

# 1. 심볼릭 링크 순환은 상한에서 오류로 끝난다.
make_repo
ln -s b "$work/repo/a-link"
ln -s a-link "$work/repo/b"
out="$(cd "$work/repo" && timeout 5 env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" KLAW_OC=key bash "$work/repo/a-link" snap 2>&1)"
rc=$?
expect_rc "링크 순환 종료" nonzero
expect_not_contains "링크 순환 무한 루프 아님" "BIN"

# 2. cargo 설정 target-dir 표기 변형은 모두 거부, 무관한 테이블은 통과.
for cfg in \
  '[build]
"target-dir" = "/tmp/x"' \
  "[build]
'target-dir' = \"/tmp/x\"" \
  'build = { target-dir = "/tmp/x" }' \
  'build . target-dir = "/tmp/x"' \
  '"build" . "target-dir" = "/tmp/x"' \
  '[ build ]
target-dir = "/tmp/x"'
do
  make_repo
  mkdir -p "$work/repo/.cargo"
  printf '%s\n' "$cfg" > "$work/repo/.cargo/config.toml"
  touch -t 202001010000 "$work/repo/.cargo/config.toml"
  out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
    CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo KLAW_OC=key \
    bash "$rs" snap 2>&1)"; rc=$?
  expect_rc "target-dir 변형 거부: $(printf '%s' "$cfg" | head -1)" nonzero
  expect_contains "target-dir 거부 메시지" "build.target-dir"
done

make_repo
mkdir -p "$work/repo/.cargo"
printf '[package.metadata]\ntarget-dir = "/tmp/x"\n' > "$work/repo/.cargo/config.toml"
touch -t 202001010000 "$work/repo/.cargo/config.toml"
out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo KLAW_OC=key \
  bash "$rs" snap 2>&1)"; rc=$?
expect_rc "무관한 테이블 target-dir 통과" 0
expect_contains "무관한 테이블 바이너리 실행" "BIN"

# 설정의 build.target 도 산출물 위치를 바꾸므로 CARGO_BUILD_TARGET 없으면 거부.
make_repo
mkdir -p "$work/repo/.cargo"
printf '[build]\ntarget = "x86_64-unknown-linux-gnu"\n' > "$work/repo/.cargo/config.toml"
touch -t 202001010000 "$work/repo/.cargo/config.toml"
out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo KLAW_OC=key \
  bash "$rs" snap 2>&1)"; rc=$?
expect_rc "설정 build.target 거부" nonzero

# 3. CARGO_BUILD_TARGET 산출물 위치를 따른다. 잘못된 triple 은 거부.
make_repo
mkdir -p "$work/repo/target/x86_64-unknown-linux-gnu/release"
cp "$work/repo/target/release/klaw-fetch" \
  "$work/repo/target/x86_64-unknown-linux-gnu/release/klaw-fetch"
touch -t 202101010000 "$work/repo/target/x86_64-unknown-linux-gnu/release/klaw-fetch"
out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo KLAW_OC=key \
  CARGO_BUILD_TARGET=x86_64-unknown-linux-gnu bash "$rs" snap 2>&1)"; rc=$?
expect_rc "CARGO_BUILD_TARGET 위치 실행" 0
expect_contains "CARGO_BUILD_TARGET 바이너리 실행" "BIN"

out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo KLAW_OC=key \
  CARGO_BUILD_TARGET=../evil bash "$rs" snap 2>&1)"; rc=$?
expect_rc "잘못된 triple 거부" nonzero

# 4. cargo 가 있으면 지문 판정에 맡겨 빌드 단계를 거친다(CARGO 환경변수 존중).
make_repo
out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO_LOG="$work/cargo.log" \
  CARGO="$work/fakebin/cargo" KLAW_OC=key RUSTC=/bin/true \
  bash "$rs" snap 2>&1)"; rc=$?
expect_rc "cargo 지문 빌드 뒤 실행" 0
if grep -q '^CARGO build ' "$work/cargo.log"; then pass "CARGO 환경변수 cargo 호출"; else fail "CARGO 환경변수 cargo 호출 (log=$(cat "$work/cargo.log"))"; fi
# 인증키는 빌드 프로세스에 상속되지 않되(#14) 수집 바이너리에는 닿는다.
if grep -q 'OC=\[\] LAW=\[\]$' "$work/cargo.log"; then pass "cargo 빌드 환경에 인증키 없음"; else fail "cargo 빌드 환경에 인증키 없음 (log=$(cat "$work/cargo.log"))"; fi
expect_contains "수집 바이너리에는 인증키 전달" "OC=[key]"

# --oc·LAW_OC 출처도 빌드 환경에서는 지워진다.
make_repo
out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO_LOG="$work/cargo.log" \
  CARGO="$work/fakebin/cargo" bash "$rs" --oc argkey snap 2>&1)"; rc=$?
expect_rc "--oc cargo 빌드 뒤 실행" 0
if grep -q 'OC=\[\] LAW=\[\]$' "$work/cargo.log"; then pass "--oc 키 cargo 빌드 환경에 없음"; else fail "--oc 키 cargo 빌드 환경에 없음 (log=$(cat "$work/cargo.log"))"; fi
expect_contains "--oc 키 수집 바이너리 전달" "OC=[argkey]"

make_repo
out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO_LOG="$work/cargo.log" \
  CARGO="$work/fakebin/cargo" LAW_OC=lawkey bash "$rs" snap 2>&1)"; rc=$?
expect_rc "LAW_OC cargo 빌드 뒤 실행" 0
if grep -q 'OC=\[\] LAW=\[\]$' "$work/cargo.log"; then pass "LAW_OC 키 cargo 빌드 환경에 없음"; else fail "LAW_OC 키 cargo 빌드 환경에 없음 (log=$(cat "$work/cargo.log"))"; fi
expect_contains "LAW_OC 키 수집 바이너리 전달" "OC=[lawkey]"

# --oc-file 은 원래 키를 환경에 올리지 않으며 빌드 환경도 비어 있다.
make_repo
printf 'filekey\n' > "$work/oc.txt"; chmod 600 "$work/oc.txt"
out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO_LOG="$work/cargo.log" \
  CARGO="$work/fakebin/cargo" KLAW_OC=envkey bash "$rs" --oc-file "$work/oc.txt" snap 2>&1)"; rc=$?
expect_rc "--oc-file cargo 빌드 뒤 실행" 0
if grep -q 'OC=\[\] LAW=\[\]$' "$work/cargo.log"; then pass "--oc-file cargo 빌드 환경에 키 없음"; else fail "--oc-file cargo 빌드 환경에 키 없음 (log=$(cat "$work/cargo.log"))"; fi
expect_contains "--oc-file 수집 바이너리 환경 키 없음" "OC=[] LAW=[]"

# fetch_all.sh 위임 경로로도 빌드 환경 음성 대조가 실행된다(#14 후속).
# 위임은 환경을 상속한 채 fetch_all_rs.sh 로 exec 하므로 제거는 그쪽에서
# 일어나지만, 위임 자체가 키를 빌드에 흘리는 회귀를 여기서 고정한다.
make_repo
out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO_LOG="$work/cargo.log" \
  CARGO="$work/fakebin/cargo" KLAW_OC=key bash "$all" snap 2>&1)"; rc=$?
expect_rc "fetch_all.sh 위임 cargo 빌드 뒤 실행" 0
if grep -q 'OC=\[\] LAW=\[\]$' "$work/cargo.log"; then pass "fetch_all.sh 위임 cargo 빌드 환경에 인증키 없음"; else fail "fetch_all.sh 위임 cargo 빌드 환경에 인증키 없음 (log=$(cat "$work/cargo.log"))"; fi
expect_contains "fetch_all.sh 위임 수집 바이너리에는 인증키 전달" "OC=[key]"

# 빌드 환경 변수가 있는데 cargo 가 없으면 낡은 바이너리를 실행하지 않는다.
for var in RUSTFLAGS CARGO_ENCODED_RUSTFLAGS CARGO_BUILD_RUSTFLAGS RUSTC \
  RUSTC_WRAPPER CARGO_PROFILE_RELEASE_LTO CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS; do
  make_repo
  out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
    CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo KLAW_OC=key \
    "$var=1" bash "$rs" snap 2>&1)"; rc=$?
  expect_rc "빌드 환경변수 $var + cargo 없음 거부" nonzero
  expect_not_contains "빌드 환경변수 $var 바이너리 미실행" "BIN"
done

# 설정 rustflags 도 같은 취급.
make_repo
mkdir -p "$work/repo/.cargo"
printf '[build]\nrustflags = ["-C", "target-cpu=native"]\n' > "$work/repo/.cargo/config.toml"
touch -t 202001010000 "$work/repo/.cargo/config.toml"
out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo KLAW_OC=key \
  bash "$rs" snap 2>&1)"; rc=$?
expect_rc "설정 rustflags + cargo 없음 거부" nonzero

# 5. 신선도: 소스 시각이 바이너리와 같거나 새로우면 cargo 없을 때 거부.
make_repo
touch -t 202101010000 "$work/repo/crates/klaw-fetch/src/main.rs"
out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo KLAW_OC=key \
  bash "$rs" snap 2>&1)"; rc=$?
expect_rc "같은 시각 소스 거부" nonzero
expect_not_contains "같은 시각 바이너리 미실행" "BIN"

make_repo
out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo KLAW_OC=key \
  bash "$rs" snap 2>&1)"; rc=$?
expect_rc "옛 소스 신선한 바이너리 실행" 0

# 6. 인증키 다듬기·출처 전환·내부 공백.
make_repo
out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo \
  bash "$rs" --oc '  key123  ' snap 2>&1)"; rc=$?
expect_rc "--oc 앞뒤 공백 다듬기" 0
expect_contains "--oc 다듬은 값 전달" "OC=[key123]"

out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo \
  bash "$rs" --oc 'a b' snap 2>&1)"; rc=$?
expect_rc "--oc 내부 공백 거부" nonzero

out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo \
  KLAW_OC='   ' LAW_OC=realkey bash "$rs" snap 2>&1)"; rc=$?
# 공백뿐인 KLAW_OC 는 미설정으로 보고 LAW_OC 로 넘어간다 (#903: klaw-fetch 와 같은 계약).
expect_rc "공백 KLAW_OC 에서 LAW_OC 로 넘어감" 0
expect_contains "공백 KLAW_OC 대신 LAW_OC 사용" "OC=[realkey]"

echo2="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo \
  KLAW_OC='' LAW_OC=realkey bash "$rs" snap 2>&1)"; rc=$?
out="$echo2"
expect_rc "빈 KLAW_OC 에서 LAW_OC 로 넘어감" 0
expect_contains "빈 KLAW_OC 대신 LAW_OC 사용" "OC=[realkey]"

out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo \
  KLAW_OC=' key9 ' bash "$rs" snap 2>&1)"; rc=$?
expect_rc "KLAW_OC 다듬기" 0
expect_contains "KLAW_OC 다듬은 값" "OC=[key9]"

out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo \
  LAW_OC='  ' bash "$rs" snap 2>&1)"; rc=$?
expect_rc "공백 LAW_OC 거부" nonzero

# 7. --oc-file 빈 파일 거부, 넓은 권한 경고.
make_repo
printf '   \n' > "$work/oc.txt"; chmod 600 "$work/oc.txt"
out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo \
  bash "$rs" --oc-file "$work/oc.txt" snap 2>&1)"; rc=$?
expect_rc "빈 oc-file 거부" nonzero
expect_not_contains "빈 oc-file 바이너리 미실행" "BIN"

printf 'keyfile\n' > "$work/oc.txt"; chmod 644 "$work/oc.txt"
out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo \
  bash "$rs" --oc-file "$work/oc.txt" snap 2>&1)"; rc=$?
expect_rc "644 oc-file 실행은 됨" 0
expect_contains "644 oc-file 권한 경고" "WARN"

chmod 600 "$work/oc.txt"
out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo \
  bash "$rs" --oc-file "$work/oc.txt" snap 2>&1)"; rc=$?
expect_rc "600 oc-file 실행" 0
expect_not_contains "600 oc-file 경고 없음" "WARN"

# 8. 타깃 중복은 한 번만, 경고와 함께.
make_repo
out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo KLAW_OC=key \
  KLAW_FETCH_TARGETS='law law admrul' bash "$all" snap 2>&1)"; rc=$?
expect_rc "환경변수 타깃 중복 실행" 0
expect_contains "환경변수 타깃 중복 제거" "[--targets] [law,admrul]"
expect_contains "환경변수 타깃 중복 경고" "WARN"

out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo KLAW_OC=key \
  bash "$rs" --targets law,law,admrul snap 2>&1)"; rc=$?
expect_rc "직접 타깃 중복 실행" 0
expect_contains "직접 타깃 중복 제거" "[--targets] [law,admrul]"

# 9. 모르는 옵션이 있으면 환경변수 타깃을 주입하지 않아 원인이 그대로 드러난다.
make_repo
out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo KLAW_OC=key \
  KLAW_FETCH_TARGETS=law bash "$all" --bogus value --targets admrul snap 2>&1)"; rc=$?
expect_rc "모르는 옵션 거부" nonzero
expect_contains "모르는 옵션 메시지" "모르는 옵션"
expect_not_contains "중복 옵션으로 가려지지 않음" "두 번"

# 10. BSD date(-Iseconds 없음) 폴백으로 시작 시각이 비지 않는다.
make_repo
cat > "$work/fakebin/date" <<'EOS'
#!/usr/bin/env bash
case "$1" in
  -Iseconds) echo "date: illegal option" >&2; exit 1 ;;
  *) printf '2026-01-01T00:00:00+0900\n' ;;
esac
EOS
chmod +x "$work/fakebin/date"
out="$(cd "$work/repo" && env -i PATH="$work/fakebin:$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo KLAW_OC=key \
  bash "$rs" snap 2>&1)"; rc=$?
expect_rc "BSD date 폴백 실행" 0
expect_contains "BSD date 폴백 시각" "2026-01-01T00:00:00+0900"

# 11. 스냅샷과 --reuse-from 이 같은 디렉터리면(아직 생성 전이어도) 거부.
make_repo
mkdir -p "$work/repo/snap"
out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo KLAW_OC=key \
  bash "$rs" --reuse-from snap snap 2>&1)"; rc=$?
expect_rc "reuse-from 같은 디렉터리 거부" nonzero
expect_not_contains "reuse-from 같은 디렉터리 미실행" "BIN"

out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo KLAW_OC=key \
  bash "$rs" --reuse-from ./newsnap/ newsnap 2>&1)"; rc=$?
expect_rc "미생성 같은 디렉터리 reuse-from 거부" nonzero
expect_not_contains "미생성 같은 디렉터리 미실행" "BIN"

# 12. --targets 개행 포함 값은 잘리지 않고 그대로 전달·이스케이프된다.
make_repo
out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo KLAW_OC=key \
  bash "$rs" --targets $'law\nbad' snap 2>&1)"; rc=$?
expect_rc "개행 포함 targets 전달" 0
expect_contains "개행 포함 targets 시작 로그 이스케이프" "\\n"
expect_contains "개행 포함 targets 인자 보존" $'[--targets] [law\nbad]'

# 13. cargo 없을 때 find 가 실패하면 낡은 바이너리를 침묵 실행하지 않는다.
make_repo
cat > "$work/fakebin/find" <<'EOS'
#!/usr/bin/env bash
echo "find: permission denied" >&2
exit 1
EOS
chmod +x "$work/fakebin/find"
out="$(cd "$work/repo" && env -i PATH="$work/fakebin:$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo KLAW_OC=key \
  bash "$rs" snap 2>&1)"; rc=$?
expect_rc "find 실패 시 거부" nonzero
expect_contains "find 실패 메시지" "신선도를 확인할 수 없습니다"
expect_not_contains "find 실패 시 바이너리 미실행" "BIN"

# 14. CARGO_BUILD_TARGET_DIR 산출물 위치를 따르고 설정 build.target-dir 도 해소한다.
make_repo
mkdir -p "$work/btd/release" "$work/repo/.cargo"
printf '[build]\ntarget-dir = "%s"\n' "$work/btd" > "$work/repo/.cargo/config.toml"
touch -t 202001010000 "$work/repo/.cargo/config.toml"
cat > "$work/btd/release/klaw-fetch" <<'EOS'
#!/usr/bin/env bash
printf 'BTD-BIN\n'
EOS
chmod +x "$work/btd/release/klaw-fetch"
touch -t 202101010000 "$work/btd/release/klaw-fetch"
out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo KLAW_OC=key \
  CARGO_BUILD_TARGET_DIR="$work/btd" bash "$rs" snap 2>&1)"; rc=$?
expect_rc "CARGO_BUILD_TARGET_DIR 실행" 0
expect_contains "CARGO_BUILD_TARGET_DIR 바이너리 선택" "BTD-BIN"

# 15. '=' 포함 따옴표 키(cfg(...))와 중첩 인라인 테이블·[env]·[profile.release] 탐지.
for cfg in \
  "target.'cfg(target_os = \"linux\")'.rustflags = [\"-C\", \"target-cpu=native\"]" \
  'target = { x86_64-unknown-linux-gnu = { rustflags = ["-C", "target-cpu=native"] } }' \
  '[profile.release]
lto = true' \
  '[env]
RUSTFLAGS = "-C target-cpu=native"'
do
  make_repo
  mkdir -p "$work/repo/.cargo"
  printf '%s\n' "$cfg" > "$work/repo/.cargo/config.toml"
  touch -t 202001010000 "$work/repo/.cargo/config.toml"
  out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
    CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo KLAW_OC=key \
    bash "$rs" snap 2>&1)"; rc=$?
  expect_rc "확장 설정 rustflags/profile/env + cargo 없음 거부" nonzero
  expect_not_contains "확장 설정 바이너리 미실행" "BIN"
done

# 16. 대시(-)로 시작하는 스냅샷(-- 뒤)·옵션 값(--옵션=-값)과 공백 포함 --oc-file.
make_repo
mkdir -p "$work/repo/-prev"
printf 'dashkey\n' > "$work/repo/-oc.txt"
chmod 644 "$work/repo/-oc.txt"
out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo \
  bash "$rs" --oc-file=-oc.txt --reuse-from=-prev -- -snap 2>&1)"; rc=$?
expect_rc "대시 시작 스냅샷·옵션 값 전달" 0
expect_contains "대시 시작 --snapshot=-snap 형태 전달" "[--snapshot=-snap]"
expect_contains "대시 시작 --reuse-from=-prev 형태 전달" "[--reuse-from=-prev]"
expect_contains "대시 시작 --oc-file=-oc.txt 형태 전달" "[--oc-file=-oc.txt]"
expect_contains "대시 시작 644 --oc-file 권한 경고" "WARN"

printf 'two tokens\n' > "$work/oc-bad.txt"
chmod 600 "$work/oc-bad.txt"
out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo \
  bash "$rs" --oc-file "$work/oc-bad.txt" snap 2>&1)"; rc=$?
expect_rc "내부 공백 --oc-file 거부" nonzero
expect_not_contains "내부 공백 --oc-file 미실행" "BIN"

ln -sf "$work/oc-good.txt" "$work/oc-link.txt"
printf 'goodkey\n' > "$work/oc-good.txt"
chmod 600 "$work/oc-good.txt"
out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo \
  bash "$rs" --oc-file "$work/oc-link.txt" snap 2>&1)"; rc=$?
expect_rc "600 대상 심볼릭 링크 --oc-file 실행" 0
expect_not_contains "600 대상 심볼릭 링크 오탐 경고 없음" "WARN"

# 17. CRLF 설정·유니코드 이스케이프 키·빌드 환경변수 누락·stat 불가 설정 (#14).
# CRLF: [build]\r 테이블과 인라인 테이블 끝 \r 를 놓치면 target-dir 를 못 본다.
make_repo
mkdir -p "$work/repo/.cargo"
printf '[build]\r\ntarget-dir = "/tmp/x"\r\n' > "$work/repo/.cargo/config.toml"
touch -t 202001010000 "$work/repo/.cargo/config.toml"
out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo KLAW_OC=key \
  bash "$rs" snap 2>&1)"; rc=$?
expect_rc "CRLF [build] target-dir 거부" nonzero
expect_contains "CRLF target-dir 거부 메시지" "build.target-dir"
expect_not_contains "CRLF target-dir 바이너리 미실행" "BIN"

make_repo
mkdir -p "$work/repo/.cargo"
printf 'build = { target-dir = "/tmp/x" }\r\n' > "$work/repo/.cargo/config.toml"
touch -t 202001010000 "$work/repo/.cargo/config.toml"
out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo KLAW_OC=key \
  bash "$rs" snap 2>&1)"; rc=$?
expect_rc "CRLF 인라인 build target-dir 거부" nonzero
expect_not_contains "CRLF 인라인 바이너리 미실행" "BIN"

make_repo
mkdir -p "$work/repo/.cargo"
printf '[build]\r\nrustflags = ["-C", "target-cpu=native"]\r\n' > "$work/repo/.cargo/config.toml"
touch -t 202001010000 "$work/repo/.cargo/config.toml"
out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo KLAW_OC=key \
  bash "$rs" snap 2>&1)"; rc=$?
expect_rc "CRLF 설정 rustflags + cargo 없음 거부" nonzero
expect_not_contains "CRLF rustflags 바이너리 미실행" "BIN"

# CRLF 무관 테이블은 통과한다 (양성 대조).
make_repo
mkdir -p "$work/repo/.cargo"
printf '[package.metadata]\r\ntarget-dir = "/tmp/x"\r\n' > "$work/repo/.cargo/config.toml"
touch -t 202001010000 "$work/repo/.cargo/config.toml"
out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo KLAW_OC=key \
  bash "$rs" snap 2>&1)"; rc=$?
expect_rc "CRLF 무관한 테이블 target-dir 통과" 0
expect_contains "CRLF 무관한 테이블 바이너리 실행" "BIN"

# 선행 BOM(U+FEFF): BOM 을 지우지 못하면 [build] 테이블 이름을 놓쳐
# target-dir 가 통과한다(fail-open). 8진 이스케이프 정규식은 로케일과
# 무관하게 3바이트로 일치하므로 C·UTF-8 로케일 모두에서 동작한다 (#108).
for bom_cfg in \
  $'\xef\xbb\xbf[build]\ntarget-dir = "/tmp/x"' \
  $'\xef\xbb\xbfbuild = { target-dir = "/tmp/x" }' \
  $'\xef\xbb\xbf[build]\nrustflags = ["-C", "target-cpu=native"]'
do
  make_repo
  mkdir -p "$work/repo/.cargo"
  printf '%s\n' "$bom_cfg" > "$work/repo/.cargo/config.toml"
  touch -t 202001010000 "$work/repo/.cargo/config.toml"
  out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
    CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo KLAW_OC=key \
    bash "$rs" snap 2>&1)"; rc=$?
  expect_rc "BOM 설정 거부: $(printf '%s' "$bom_cfg" | tail -1)" nonzero
  expect_not_contains "BOM 설정 바이너리 미실행" "BIN"
done

# BOM 무관 테이블은 통과한다 (양성 대조).
make_repo
mkdir -p "$work/repo/.cargo"
printf '\xef\xbb\xbf[package.metadata]\ntarget-dir = "/tmp/x"\n' > "$work/repo/.cargo/config.toml"
touch -t 202001010000 "$work/repo/.cargo/config.toml"
out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo KLAW_OC=key \
  bash "$rs" snap 2>&1)"; rc=$?
expect_rc "BOM 무관 테이블 target-dir 통과" 0
expect_contains "BOM 무관 테이블 바이너리 실행" "BIN"

# 유니코드 이스케이프 키: TOML 기본 문자열 키의 \uXXXX 는 디코딩해 대조한다.
for cfg in \
  '[build]
"target\u002ddir" = "/tmp/x"' \
  '["\u0062uild"]
target-dir = "/tmp/x"' \
  'build = { "target\u002ddir" = "/tmp/x" }' \
  '[build]
"target\U0000002ddir" = "/tmp/x"'
do
  make_repo
  mkdir -p "$work/repo/.cargo"
  printf '%s\n' "$cfg" > "$work/repo/.cargo/config.toml"
  touch -t 202001010000 "$work/repo/.cargo/config.toml"
  out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
    CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo KLAW_OC=key \
    bash "$rs" snap 2>&1)"; rc=$?
  expect_rc "유니코드 이스케이프 키 target-dir 거부: $(printf '%s' "$cfg" | head -1)" nonzero
  expect_not_contains "유니코드 이스케이프 키 바이너리 미실행" "BIN"
done

# 이스케이프 무관 키는 통과한다 (양성 대조).
make_repo
mkdir -p "$work/repo/.cargo"
printf '[build]\n"target\\u002ddirx" = "/tmp/x"\n' > "$work/repo/.cargo/config.toml"
touch -t 202001010000 "$work/repo/.cargo/config.toml"
out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo KLAW_OC=key \
  bash "$rs" snap 2>&1)"; rc=$?
expect_rc "이스케이프 무관 키 통과" 0
expect_contains "이스케이프 무관 키 바이너리 실행" "BIN"

# 깨진 \u 이스케이프는 유효하지 않은 TOML 이므로 읽을 수 없음으로 거부한다.
make_repo
mkdir -p "$work/repo/.cargo"
printf '[build]\n"target\\uzzzzdir" = "/tmp/x"\n' > "$work/repo/.cargo/config.toml"
touch -t 202001010000 "$work/repo/.cargo/config.toml"
out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo KLAW_OC=key \
  bash "$rs" snap 2>&1)"; rc=$?
expect_rc "깨진 유니코드 이스케이프 키 거부" nonzero
expect_not_contains "깨진 이스케이프 바이너리 미실행" "BIN"

# 빌드 영향 환경변수: CARGO_BUILD_* rustc 계열과 RUSTUP_TOOLCHAIN 도
# cargo 없을 때 신선도 판정 불가로 거부한다.
for var in CARGO_BUILD_RUSTC CARGO_BUILD_RUSTC_WRAPPER \
  CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER RUSTUP_TOOLCHAIN; do
  make_repo
  out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
    CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo KLAW_OC=key \
    "$var=1" bash "$rs" snap 2>&1)"; rc=$?
  expect_rc "빌드 환경변수 $var + cargo 없음 거부" nonzero
  expect_not_contains "빌드 환경변수 $var 바이너리 미실행" "BIN"
done

# [env] 테이블의 CARGO_BUILD_RUSTC 계열도 같은 취급.
make_repo
mkdir -p "$work/repo/.cargo"
printf '[env]\nCARGO_BUILD_RUSTC_WRAPPER = "/bin/true"\n' > "$work/repo/.cargo/config.toml"
touch -t 202001010000 "$work/repo/.cargo/config.toml"
out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
  CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo KLAW_OC=key \
  bash "$rs" snap 2>&1)"; rc=$?
expect_rc "[env] CARGO_BUILD_RUSTC_WRAPPER + cargo 없음 거부" nonzero
expect_not_contains "[env] rustc 계열 바이너리 미실행" "BIN"

# stat 불가 설정: .cargo 에 실행 권한이 없어 설정 유무를 단정할 수 없으면
# 침묵 통과하지 않고 거부한다 (root 는 권한 검사를 우회하므로 건너뜀).
# root 실행에서는 건너뛴 사실을 한 줄로 드러내 통과 건수만 보고 오인하지 않게 한다.
if [ "$(id -u)" -ne 0 ]; then
  make_repo
  mkdir -p "$work/repo/.cargo"
  printf '[build]\ntarget-dir = "/tmp/x"\n' > "$work/repo/.cargo/config.toml"
  touch -t 202001010000 "$work/repo/.cargo/config.toml"
  chmod 000 "$work/repo/.cargo"
  out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
    CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo KLAW_OC=key \
    bash "$rs" snap 2>&1)"; rc=$?
  chmod 755 "$work/repo/.cargo"
  expect_rc "실행 권한 없는 .cargo 설정 거부" nonzero
  expect_not_contains "stat 불가 설정 바이너리 미실행" "BIN"
else
  skip "실행 권한 없는 .cargo 설정 거부 (root 는 권한 검사를 우회해 단언 2건 생략)"
fi

# 18. 여러 줄 문자열(삼중 따옴표) 안의 불균형 괄호 (#108 적대 검증 validNB2).
# 스캐너는 삼중 따옴표 문자열 경계를 추적하지 않아, 문자열 안의 ']' 는
# balance < 0 가드로, '[' 는 pending 이 남아 END 가드로 거부된다. 이 설정들은
# 유효한 TOML 이고 cargo 도 받아들이지만(cargo metadata --no-deps rc=0),
# 방향은 과잉 거부(fail-closed)라 안전하다. 두 가드가 실제로 동작함을 고정한다.
for cfg in \
  "FOO = '''
text ] here
'''" \
  'FOO = """
text [ here
"""' \
  "FOO = '''
text [ here
'''"
do
  make_repo
  mkdir -p "$work/repo/.cargo"
  printf '%s\n' "$cfg" > "$work/repo/.cargo/config.toml"
  touch -t 202001010000 "$work/repo/.cargo/config.toml"
  out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
    CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo KLAW_OC=key \
    bash "$rs" snap 2>&1)"; rc=$?
  expect_rc "여러 줄 문자열 불균형 괄호 거부: $(printf '%s' "$cfg" | sed -n 2p)" nonzero
  expect_contains "여러 줄 문자열 읽을 수 없음 메시지" "cargo 설정을 읽을 수 없습니다"
  expect_not_contains "여러 줄 문자열 불균형 괄호 바이너리 미실행" "BIN"
done

# 여러 줄 문자열 안의 괄호가 균형을 이루거나 괄호가 없으면 통과한다 (양성 대조).
for cfg in \
  'FOO = """
[
]
"""' \
  'FOO = """
text
"""'
do
  make_repo
  mkdir -p "$work/repo/.cargo"
  printf '%s\n' "$cfg" > "$work/repo/.cargo/config.toml"
  touch -t 202001010000 "$work/repo/.cargo/config.toml"
  out="$(cd "$work/repo" && env -i PATH="$PATH" HOME="$work/home" \
    CARGO_HOME="$work/cargo-home" CARGO=/nonexistent/cargo KLAW_OC=key \
    bash "$rs" snap 2>&1)"; rc=$?
  expect_rc "여러 줄 문자열 양성 대조 통과: $(printf '%s' "$cfg" | sed -n 2p)" 0
  expect_contains "여러 줄 문자열 양성 대조 바이너리 실행" "BIN"
done

# root 스킵 고지 고정 (#114 적대 검증 validNB1). 비root 실행에서는 위 else 가지가
# 실행되지 않아 skip 호출과 그 문구가 어떤 단언에도 걸리지 않는다. `id -u` 만 0 으로
# 속이는 PATH shim 으로 이 스크립트를 다시 실행해, root 분기가 고지 한 줄을 내고
# chmod 000 단언 2건만 건너뛰는지 stdout 으로 확인한다.
if [ "$(id -u)" -ne 0 ]; then
  # root 모의 재실행이 이 블록에 다시 들어오면 id shim 이나 root 분기 가드가 함께
  # 회귀한 것이다. 한 번만 재실행해야 하므로 즉시 FAIL 해 무한 재귀를 끊는다 (#115 적대 검증 validNB1).
  if [ -n "${KLAW_ROOT_SIM_CHILD:-}" ]; then
    echo "FAIL - root 모의 재실행이 재귀했습니다 (root 분기 가드·id shim 회귀)" >&2
    exit 1
  fi
  mkdir -p "$work/fakeid"
  real_id="$(command -v id)"
  cat > "$work/fakeid/id" <<EOS
#!/usr/bin/env bash
if [ "\${1:-}" = "-u" ]; then printf '0\\n'; exit 0; fi
exec "$real_id" "\$@"
EOS
  chmod +x "$work/fakeid/id"
  ok_before=$passes
  # 내부 재실행이 정지·장기 행에 빠져도 CI 작업 timeout 까지 기다리지 않도록 상한을 둔다
  # (#115 적대 검증 validNB1). timeout 이 없는 환경에서는 종전처럼 상한 없이 실행한다.
  timeout_wrap=""
  if command -v timeout >/dev/null 2>&1; then timeout_wrap="timeout 120"; fi
  out="$(env -i PATH="$work/fakeid:$PATH" HOME="$work/home" KLAW_ROOT_SIM_CHILD=1 \
    $timeout_wrap bash "$here/test_fetch_wrappers.sh" 2>&1)"; rc=$?
  inner_ok="$(printf '%s\n' "$out" | grep -c '^ok - ')"
  inner_skip="$(printf '%s\n' "$out" | grep -c '^skip - ')"
  expect_rc "root 모의 실행 정상 종료" 0
  expect_contains "root 스킵 고지 문구" \
    "skip - 실행 권한 없는 .cargo 설정 거부 (root 는 권한 검사를 우회해 단언 2건 생략)"
  if [ "$inner_skip" -eq 1 ]; then pass "root 스킵 고지 정확히 1줄";
  else fail "root 스킵 고지 정확히 1줄 (skip=$inner_skip)"; fi
  if [ "$inner_ok" -eq "$((ok_before - 2))" ]; then pass "root 모의 실행은 chmod 000 단언 2건만 건너뜀 (ok=$inner_ok)";
  else fail "root 모의 실행은 chmod 000 단언 2건만 건너뜀 (ok=$inner_ok, 기대=$((ok_before - 2)))"; fi
fi

if [ "$failures" -ne 0 ]; then
  printf 'fetch wrapper 시험 실패 %d건\n' "$failures" >&2
  exit 1
fi
printf 'FETCH WRAPPER TESTS OK\n'
