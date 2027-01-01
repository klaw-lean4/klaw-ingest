#!/usr/bin/env bash
# law.go.kr OpenAPI 전체 스냅샷 수집기 (Rust: klaw-fetch, 93개 타깃 + 국세법령정보시스템 통합).
# 이미 받은 파일·목록 페이지는 건너뛰며, --reuse-from 으로 이전 스냅샷의 무변경 본문을 하드링크 재사용합니다.
# 국세법령정보시스템 본문은 기본으로 함께 받습니다. 빼려면 --no-nts 를 주세요.
#
#   bash scripts/fetch/fetch_all_rs.sh --oc <인증키> <스냅샷 디렉터리> [rps] [workers]
#   KLAW_OC=<인증키> bash scripts/fetch/fetch_all_rs.sh --reuse-from snap/prev snap/$(date +%F)
#   KLAW_OC=<인증키> bash scripts/fetch/fetch_all_rs.sh --tier core snap/$(date +%F) 4 4
#
# 옵션은 스냅샷 디렉터리 앞에 둡니다. 모르는 옵션, 중복 옵션, 빈 값, 서로 충돌하는
# 옵션 조합은 수집 시작 전에 사용법 오류(종료 코드 2)로 거부합니다.
# 인증키는 https://open.law.go.kr 에서 발급받습니다. 셸 기록에 남기지 않으려면 KLAW_OC 환경변수나 --oc-file 을 쓰세요.
set -euo pipefail

# 심볼릭 링크로 실행해도 실제 스크립트 위치를 기준으로 저장소 루트를 잡는다.
script_src="${BASH_SOURCE[0]}"
link_hops=0
while [ -L "$script_src" ]; do
  link_hops=$((link_hops + 1))
  if [ "$link_hops" -gt 40 ]; then
    echo "ERROR: 스크립트 심볼릭 링크 순환이 의심됩니다: $script_src" >&2
    exit 1
  fi
  script_dir="$(cd "$(dirname "$script_src")" && pwd -P)"
  script_src="$(readlink "$script_src")"
  case "$script_src" in
    /*) ;;
    *) script_src="$script_dir/$script_src" ;;
  esac
done
here="$(cd "$(dirname "$script_src")" && pwd -P)"
repo_root="$(cd "$here/../.." && pwd -P)"

usage_error() {
  printf '사용법 오류: %s\n' "$1" >&2
  echo "도움말은 --help 를 단독으로 실행하세요." >&2
  exit 2
}

if [ $# -eq 1 ]; then
  case "$1" in
    -h|--help) sed -n '2,12p' "$here/$(basename "$script_src")"; exit 0 ;;
  esac
fi

oc=""
oc_file=""
reuse_from=""
tier="all"
targets=""
base_url="https://www.law.go.kr/DRF"
include_nts="true"
nts_rps=""
nts_workers=""
nts_staging=""
nts_max_consec=""

seen=" "
tier_seen="false"
targets_seen="false"
oc_seen="false"
oc_file_seen="false"
nts_opt_seen="false"

mark_seen() {
  case "$seen" in
    *" $1 "*) usage_error "옵션을 두 번 줄 수 없습니다: $2" ;;
  esac
  seen="$seen$1 "
}

assign_value() {
  # $1=옵션 이름(-- 포함), $2=값
  mark_seen "${1#--}" "$1"
  case "$1" in
    --oc) oc="$2"; oc_seen="true" ;;
    --oc-file) oc_file="$2"; oc_file_seen="true" ;;
    --reuse-from) reuse_from="$2" ;;
    --tier) tier="$2"; tier_seen="true" ;;
    --targets) targets="$2"; targets_seen="true" ;;
    --base-url) base_url="$2" ;;
    --nts-rps) nts_rps="$2"; nts_opt_seen="true" ;;
    --nts-workers) nts_workers="$2"; nts_opt_seen="true" ;;
    --nts-staging) nts_staging="$2"; nts_opt_seen="true" ;;
    --nts-max-consecutive-fails) nts_max_consec="$2"; nts_opt_seen="true" ;;
  esac
}

args=()
end_opts="false"
positional_started="false"
while [ $# -gt 0 ]; do
  if [ "$end_opts" = "true" ]; then
    [ -n "$1" ] || usage_error "빈 위치 인자는 줄 수 없습니다"
    args+=("$1")
    [ "${#args[@]}" -le 3 ] || usage_error "위치 인자는 <스냅샷> [rps] [workers] 까지만 받습니다"
    shift
    continue
  fi
  case "$1" in
    --)
      end_opts="true"
      shift
      ;;
    -h|--help)
      usage_error "도움말(-h/--help)은 단독으로만 쓸 수 있습니다"
      ;;
    --oc|--oc-file|--reuse-from|--tier|--targets|--base-url|--nts-rps|--nts-workers|--nts-staging|--nts-max-consecutive-fails)
      [ "$positional_started" = "false" ] || usage_error "옵션은 스냅샷 디렉터리 앞에 두세요: $1"
      [ $# -ge 2 ] || usage_error "$1 뒤에 값이 없습니다"
      case "$2" in
        "") usage_error "$1 뒤에 빈 값은 줄 수 없습니다" ;;
        -*) usage_error "$1 뒤의 값이 옵션처럼 보입니다: $(printf '%q' "$2") (대시로 시작하는 값은 $1=<값> 형태를 쓰세요)" ;;
      esac
      assign_value "$1" "$2"
      shift 2
      ;;
    --oc=*|--oc-file=*|--reuse-from=*|--tier=*|--targets=*|--base-url=*|--nts-rps=*|--nts-workers=*|--nts-staging=*|--nts-max-consecutive-fails=*)
      [ "$positional_started" = "false" ] || usage_error "옵션은 스냅샷 디렉터리 앞에 두세요: ${1%%=*}"
      opt_name="${1%%=*}"
      opt_value="${1#*=}"
      [ -n "$opt_value" ] || usage_error "$opt_name 뒤에 빈 값은 줄 수 없습니다"
      assign_value "$opt_name" "$opt_value"
      shift
      ;;
    --include-nts|--no-nts)
      [ "$positional_started" = "false" ] || usage_error "옵션은 스냅샷 디렉터리 앞에 두세요: $1"
      mark_seen "nts" "--include-nts/--no-nts"
      if [ "$1" = "--include-nts" ]; then
        include_nts="true"
      else
        include_nts="false"
      fi
      shift
      ;;
    -*)
      usage_error "모르는 옵션입니다: $(printf '%q' "$1")"
      ;;
    *)
      [ -n "$1" ] || usage_error "빈 위치 인자는 줄 수 없습니다"
      args+=("$1")
      [ "${#args[@]}" -le 3 ] || usage_error "위치 인자는 <스냅샷> [rps] [workers] 까지만 받습니다"
      positional_started="true"
      shift
      ;;
  esac
done

[ "${#args[@]}" -ge 1 ] || usage_error "스냅샷 디렉터리를 주세요 (예: snap/$(date +%F))"
snap="${args[0]}"
rps="${args[1]:-4.0}"
workers="${args[2]:-4}"
norm_dir_path() {
  local p="$1" d b dp
  while [ "${p#./}" != "$p" ]; do p="${p#./}"; done
  while [ "$p" != "/" ] && [ "${p%/}" != "$p" ]; do p="${p%/}"; done
  [ -n "$p" ] || p="."
  if [ -d "$p" ]; then
    (cd -- "$p" 2>/dev/null && pwd -P) || printf '%s' "$p"
    return
  fi
  case "$p" in
    */*) d="${p%/*}"; [ -n "$d" ] || d="/"; b="${p##*/}" ;;
    *) d="."; b="$p" ;;
  esac
  if [ "$b" = "." ]; then
    (cd -- "$d" 2>/dev/null && pwd -P) || printf '%s' "$d"
  elif [ "$b" = ".." ] && [ -d "$d/.." ]; then
    (cd -- "$d/.." 2>/dev/null && pwd -P) || printf '%s' "$p"
  elif [ -d "$d" ]; then
    dp="$(cd -- "$d" 2>/dev/null && pwd -P)" || dp="$d"
    if [ "$dp" = "/" ]; then printf '/%s' "$b"; else printf '%s/%s' "$dp" "$b"; fi
  else
    printf '%s' "$p"
  fi
}
if [ -n "$reuse_from" ]; then
  if { [ -e "$snap" ] && [ "$snap" -ef "$reuse_from" ]; } \
    || [ "$(norm_dir_path "$snap")" = "$(norm_dir_path "$reuse_from")" ]; then
    usage_error "스냅샷 디렉터리와 --reuse-from 이 같은 디렉터리입니다: $(printf '%q' "$snap")"
  fi
fi

is_positive_number() {
  case "$1" in
    *[!0-9.]*|""|"."|*.*.*) return 1 ;;
  esac
  case "$1" in
    *[1-9]*) return 0 ;;
    *) return 1 ;;
  esac
}

is_positive_int() {
  case "$1" in
    ""|*[!0-9]*) return 1 ;;
  esac
  case "$1" in
    *[1-9]*) return 0 ;;
    *) return 1 ;;
  esac
}

is_nonnegative_int() {
  case "$1" in
    ""|*[!0-9]*) return 1 ;;
    *) return 0 ;;
  esac
}

has_nonspace() {
  case "$1" in
    *[![:space:]]*) return 0 ;;
    *) return 1 ;;
  esac
}

is_positive_number "$rps" || usage_error "rps 는 양수여야 합니다: $(printf '%q' "$rps")"
is_positive_int "$workers" || usage_error "workers 는 양의 정수여야 합니다: $(printf '%q' "$workers")"

case "$tier" in
  existing|core|bulk|all) ;;
  *) usage_error "--tier 값은 existing|core|bulk|all 중 하나여야 합니다: $(printf '%q' "$tier")" ;;
esac
if [ "$targets_seen" = "true" ]; then
  [ "$tier_seen" = "false" ] || usage_error "--tier 와 --targets 는 함께 줄 수 없습니다"
  if [[ "$targets" =~ (^|,)[[:space:]]*(,|$) ]]; then
    usage_error "--targets 목록에 빈 항목이 있습니다: $(printf '%q' "$targets")"
  fi
  # 중복 타깃은 한 번만 돌린다(두 번 돌리면 status 덮어쓰기와 요청 중복).
  # read 기본 구분자(\n)로 읽으면 개행 뒤 문자열이 잘려 침묵 통과하므로 NUL 구분자를 쓴다.
  deduped_targets=""
  seen_targets=()
  IFS=',' read -r -d '' -a target_items < <(printf '%s\0' "$targets") || true
  for item in "${target_items[@]}"; do
    item="${item#"${item%%[![:space:]]*}"}"
    item="${item%"${item##*[![:space:]]}"}"
    is_dup="false"
    for seen_item in ${seen_targets[@]+"${seen_targets[@]}"}; do
      [ "$seen_item" = "$item" ] && is_dup="true"
    done
    if [ "$is_dup" = "true" ]; then
      echo "WARN: 중복 타깃 '$item' 은 한 번만 수집합니다." >&2
      continue
    fi
    seen_targets+=("$item")
    if [ -n "$deduped_targets" ]; then
      deduped_targets="$deduped_targets,$item"
    else
      deduped_targets="$item"
    fi
  done
  targets="$deduped_targets"
fi
if [ "$include_nts" = "false" ] && [ "$nts_opt_seen" = "true" ]; then
  usage_error "--no-nts 와 --nts-* 옵션은 함께 줄 수 없습니다"
fi
if [ -n "$nts_rps" ]; then
  is_positive_number "$nts_rps" || usage_error "--nts-rps 는 양수여야 합니다: $(printf '%q' "$nts_rps")"
fi
if [ -n "$nts_workers" ]; then
  is_positive_int "$nts_workers" || usage_error "--nts-workers 는 양의 정수여야 합니다: $(printf '%q' "$nts_workers")"
fi
if [ -n "$nts_max_consec" ]; then
  is_nonnegative_int "$nts_max_consec" || usage_error "--nts-max-consecutive-fails 는 0 이상의 정수여야 합니다: $(printf '%q' "$nts_max_consec")"
fi
case "$base_url" in
  http://?*|https://?*) ;;
  *) usage_error "--base-url 은 http:// 또는 https:// 주소여야 합니다: $(printf '%q' "$base_url")" ;;
esac
case "$base_url" in
  *[[:space:]]*) usage_error "--base-url 에 공백을 넣을 수 없습니다" ;;
esac

# 인증키 출처는 하나로 확정한다. 자식에게는 고른 출처 하나만 보인다.
# 앞뒤 공백은 다듬고, 내부 공백은 거부한다. 빈 값·공백뿐인 환경변수는 미설정으로 보고
# 다음 출처(KLAW_OC → LAW_OC)로 넘어간다 — klaw-fetch·klaw-kb 와 같은 계약(#903).
trim_ws() {
  local v="$1"
  v="${v#"${v%%[![:space:]]*}"}"
  v="${v%"${v##*[![:space:]]}"}"
  printf '%s' "$v"
}
oc_trimmed=""
validate_oc_value() {
  # $1=출처 이름, $2=원본 값. 결과는 oc_trimmed.
  oc_trimmed="$(trim_ws "$2")"
  if [ -z "$oc_trimmed" ]; then
    usage_error "$1 값이 공백뿐입니다. 인증키를 주거나 변수를 지우세요."
  fi
  case "$oc_trimmed" in
    *[[:space:]]*) usage_error "$1 값에 공백이 들어 있습니다." ;;
  esac
}
if [ "$oc_seen" = "true" ] && [ "$oc_file_seen" = "true" ]; then
  usage_error "--oc 와 --oc-file 은 함께 줄 수 없습니다"
fi
if [ "$oc_file_seen" = "true" ]; then
  if [ ! -f "$oc_file" ] || [ ! -r "$oc_file" ]; then
    echo "ERROR: --oc-file 을 읽을 수 있는 일반 파일로 주세요: $(printf '%q' "$oc_file")" >&2
    exit 1
  fi
  if [ "$(tr -d '\000' < "$oc_file" | wc -c)" -ne "$(wc -c < "$oc_file")" ]; then
    echo "ERROR: --oc-file 에 NUL 바이트가 들어 있습니다: $(printf '%q' "$oc_file")" >&2
    exit 1
  fi
  oc_file_trimmed="$(trim_ws "$(cat -- "$oc_file")")"
  if [ -z "$oc_file_trimmed" ]; then
    echo "ERROR: --oc-file 이 비어 있습니다(공백뿐): $(printf '%q' "$oc_file")" >&2
    exit 1
  fi
  case "$oc_file_trimmed" in
    *[[:space:]]*)
      unset oc_file_trimmed
      echo "ERROR: --oc-file 값에 공백이나 여러 줄이 들어 있습니다: $(printf '%q' "$oc_file")" >&2
      exit 1
      ;;
  esac
  unset oc_file_trimmed
  oc_find_path="$oc_file"
  case "$oc_find_path" in
    -*) oc_find_path="./$oc_find_path" ;;
  esac
  if [ -n "$(find -L "$oc_find_path" -prune \( -perm -040 -o -perm -004 \) -print 2>/dev/null)" ]; then
    echo "WARN: --oc-file 을 다른 사용자가 읽을 수 있습니다. 권한 600 을 권합니다: $(printf '%q' "$oc_file")" >&2
  fi
  unset KLAW_OC LAW_OC
elif [ "$oc_seen" = "true" ]; then
  validate_oc_value "--oc" "$oc"
  # 인자 대신 환경변수로 넘겨 ps 에 키가 노출되지 않게 한다.
  export KLAW_OC="$oc_trimmed"
  unset LAW_OC
elif [ -n "$(trim_ws "${KLAW_OC:-}")" ]; then
  validate_oc_value "KLAW_OC" "$KLAW_OC"
  export KLAW_OC="$oc_trimmed"
  unset LAW_OC
elif [ -n "$(trim_ws "${LAW_OC:-}")" ]; then
  validate_oc_value "LAW_OC" "$LAW_OC"
  export KLAW_OC="$oc_trimmed"
  unset LAW_OC
else
  echo "인증키가 없습니다: --oc <키>, --oc-file <경로>, 또는 KLAW_OC/LAW_OC 환경변수" >&2
  exit 1
fi

# 빌드 산출물 위치는 CARGO_TARGET_DIR 와 CARGO_BUILD_TARGET 를 따른다
# (상대 경로는 현재 디렉터리 기준). .cargo 설정의 build.target-dir·
# build.target 는 래퍼가 해석하지 않으므로, 설정돼 있는데 대응 환경변수가
# 없으면 엉뚱한 위치의 낡은 바이너리를 실행하지 않고 거부한다.
# cargo 가 읽는 설정은 현재 디렉터리와 매니페스트 디렉터리의 모든 상위
# .cargo/config.toml·.cargo/config 와 $CARGO_HOME(기본 $HOME/.cargo) 아래
# 두 파일이므로, 그 전부를 검사한다. 설정을 읽지 못하면 침묵 통과하지 않는다.
# 표기 변형(따옴표 키, 인라인 테이블, 점 주변 공백)까지 보고, 빌드와
# 무관한 테이블의 같은 이름 키에는 걸리지 않는다.
config_target_dir_file=""
config_target_file=""
config_rustflags="false"
config_files=()

scan_cargo_config() {
  cargo_config="$1"
  if [ ! -e "$cargo_config" ] && [ ! -L "$cargo_config" ]; then
    # 가장 가까운 실재 조상 디렉터리에 실행 권한이 없으면 설정이 있어도
    # stat 이 실패해 부재로 보이므로, 부재를 단정하지 않고 거부한다 (#14).
    # 조상이 파일(또는 깨진 링크)이면 그 아래 설정은 실재할 수 없다.
    scan_ancestor="$(dirname "$cargo_config")"
    while [ ! -e "$scan_ancestor" ] && [ ! -L "$scan_ancestor" ]; do
      scan_parent="$(dirname "$scan_ancestor")"
      [ "$scan_parent" = "$scan_ancestor" ] && break
      scan_ancestor="$scan_parent"
    done
    if [ -d "$scan_ancestor" ] && [ ! -x "$scan_ancestor" ]; then
      echo "ERROR: cargo 설정을 읽을 수 없습니다: $cargo_config" >&2
      exit 1
    fi
    return 0
  fi
  if [ ! -f "$cargo_config" ] || [ ! -r "$cargo_config" ]; then
    echo "ERROR: cargo 설정을 읽을 수 없습니다: $cargo_config" >&2
    exit 1
  fi
  config_files+=("$cargo_config")
  scan_out=""
  if ! scan_out="$(awk '
    function trim(v) { gsub(/^[ \t\r]+|[ \t\r]+$/, "", v); return v }
    function strip_comment(line,   out, i, c, sq, dq) {
      out = ""; sq = 0; dq = 0
      for (i = 1; i <= length(line); i++) {
        c = substr(line, i, 1)
        if (dq && c == "\\") { out = out c substr(line, i + 1, 1); i++; continue }
        if (c == "\"" && !sq) dq = !dq
        else if (c == "\047" && !dq) sq = !sq
        else if (c == "#" && !sq && !dq) break
        out = out c
      }
      return out
    }
    function balance(line,   i, c, sq, dq, b) {
      sq = 0; dq = 0; b = 0
      for (i = 1; i <= length(line); i++) {
        c = substr(line, i, 1)
        if (dq && c == "\\") { i++; continue }
        if (c == "\"" && !sq) dq = !dq
        else if (c == "\047" && !dq) sq = !sq
        else if (!sq && !dq && (c == "{" || c == "[")) b++
        else if (!sq && !dq && (c == "}" || c == "]")) b--
      }
      return b
    }
    # 점으로 나뉜 키를 정규화한다: 각 조각의 공백·따옴표를 벗긴다.
    # 기본 문자열 키의 유니코드 이스케이프(\uXXXX·\UXXXXXXXX)는 디코딩해
    # 대조한다: "target\u002ddir" 가 target-dir 탐지를 피하지 못하게 (#14).
    # 인쇄 가능 ASCII 밖은 알려진 키와 일치할 수 없는 자리표시자로 바꾸고,
    # 깨진 이스케이프는 유효하지 않은 TOML 이므로 읽을 수 없음으로 거부한다.
    function norm_key(key,   out, seg, i, c, sq, dq, n, parts, esc, hexlen, code, j, d) {
      n = 0; seg = ""; sq = 0; dq = 0
      for (i = 1; i <= length(key); i++) {
        c = substr(key, i, 1)
        if (dq && c == "\\") {
          esc = substr(key, i + 1, 1)
          if (esc == "u" || esc == "U") {
            hexlen = (esc == "u") ? 4 : 8
            code = 0
            for (j = 1; j <= hexlen; j++) {
              d = index("0123456789abcdef", tolower(substr(key, i + 1 + j, 1))) - 1
              if (d < 0) exit 1
              code = code * 16 + d
            }
            if (code > 1114111 || (code >= 55296 && code <= 57343)) exit 1
            seg = seg ((code >= 32 && code <= 126) ? sprintf("%c", code) : "?")
            i += 1 + hexlen
            continue
          }
          if (esc == "\"" || esc == "\\") { seg = seg esc; i++; continue }
          if (esc == "b" || esc == "t" || esc == "n" || esc == "f" || esc == "r") {
            seg = seg "?"; i++; continue
          }
          exit 1
        }
        if (c == "\"" && !sq) { dq = !dq; continue }
        if (c == "\047" && !dq) { sq = !sq; continue }
        if (c == "." && !sq && !dq) { parts[++n] = trim(seg); seg = ""; continue }
        seg = seg c
      }
      parts[++n] = trim(seg)
      out = parts[1]
      for (i = 2; i <= n; i++) out = out "." parts[i]
      return out
    }
    function find_eq(s,   i, c, sq, dq, depth) {
      sq = 0; dq = 0; depth = 0
      for (i = 1; i <= length(s); i++) {
        c = substr(s, i, 1)
        if (dq && c == "\\") { i++; continue }
        if (c == "\"" && !sq) dq = !dq
        else if (c == "\047" && !dq) sq = !sq
        else if (!sq && !dq && (c == "{" || c == "[")) depth++
        else if (!sq && !dq && (c == "}" || c == "]")) depth--
        else if (!sq && !dq && depth == 0 && c == "=") return i
      }
      return 0
    }
    function check_path(path) {
      if (path == "build.target-dir" || path == "env.CARGO_TARGET_DIR" || path == "env.CARGO_BUILD_TARGET_DIR") print "target-dir"
      else if (path == "build.target" || path == "env.CARGO_BUILD_TARGET") print "target"
      else if (path == "build.rustflags" || path == "build.rustc" || path == "build.rustc-wrapper" || path == "build.rustc-workspace-wrapper") print "rustflags"
      else if (path ~ /^target\..*\.(rustflags|linker)$/) print "rustflags"
      else if (path == "profile.release" || path ~ /^profile\.release\./) print "rustflags"
      else if (path ~ /^env\.(RUSTFLAGS|CARGO_ENCODED_RUSTFLAGS|CARGO_BUILD_RUSTFLAGS|RUSTC|RUSTC_WRAPPER|RUSTC_WORKSPACE_WRAPPER|CARGO_BUILD_RUSTC|CARGO_BUILD_RUSTC_WRAPPER|CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER|CARGO_PROFILE_RELEASE_.*|CARGO_TARGET_.*_(RUSTFLAGS|LINKER))$/) print "rustflags"
    }
    # 인라인 테이블 본문을 재귀적으로 훑는다.
    function check_inline(prefix, body,   i, c, sq, dq, depth, part, eq, k, val, subpath) {
      sq = 0; dq = 0; depth = 0; part = ""
      for (i = 1; i <= length(body) + 1; i++) {
        c = (i <= length(body)) ? substr(body, i, 1) : ","
        if (dq && c == "\\") { part = part c substr(body, i + 1, 1); i++; continue }
        if (c == "\"" && !sq) dq = !dq
        else if (c == "\047" && !dq) sq = !sq
        else if (!sq && !dq && (c == "{" || c == "[")) depth++
        else if (!sq && !dq && (c == "}" || c == "]")) depth--
        if (c == "," && !sq && !dq && depth == 0) {
          eq = find_eq(part)
          if (eq > 0) {
            k = norm_key(substr(part, 1, eq - 1))
            val = trim(substr(part, eq + 1))
            subpath = prefix "." k
            check_path(subpath)
            if (val ~ /^\{.*\}$/) {
              check_inline(subpath, substr(val, 2, length(val) - 2))
            }
          }
          part = ""
        } else {
          part = part c
        }
      }
    }
    BEGIN { table = ""; pending = "" }
    {
      sub(/\r$/, "", $0)
      # 선행 BOM(U+FEFF) 제거. 8진 이스케이프는 로케일과 무관하게 3바이트로
      # 일치한다 — substr($0,4) 는 UTF-8 로케일에서 BOM 1글자라 어긋난다 (#108).
      sub(/^\357\273\277/, "", $0)
      line = strip_comment($0)
      if (pending != "") line = pending " " line
      if (balance(line) > 0) { pending = line; next }
      if (balance(line) < 0) { exit 1 }
      pending = ""
      line = trim(line)
      if (line == "") next
      if (line ~ /^\[\[.*\]\]$/) {
        inner = substr(line, 3, length(line) - 4)
        table = norm_key(inner)
        next
      }
      if (line ~ /^\[.*\]$/) {
        inner = substr(line, 2, length(line) - 2)
        table = norm_key(inner)
        next
      }
      eq = find_eq(line)
      if (eq == 0) next
      key = norm_key(substr(line, 1, eq - 1))
      value = trim(substr(line, eq + 1))
      path = (table == "") ? key : table "." key
      check_path(path)
      if (value ~ /^\{.*\}$/) {
        check_inline(path, substr(value, 2, length(value) - 2))
      }
    }
    END { if (pending != "") exit 1 }
  ' "$cargo_config")"; then
    echo "ERROR: cargo 설정을 읽을 수 없습니다: $cargo_config" >&2
    exit 1
  fi
  case "
$scan_out
" in
    *"
target-dir
"*) [ -n "$config_target_dir_file" ] || config_target_dir_file="$cargo_config" ;;
  esac
  case "
$scan_out
" in
    *"
target
"*) [ -n "$config_target_file" ] || config_target_file="$cargo_config" ;;
  esac
  case "
$scan_out
" in
    *"
rustflags
"*) config_rustflags="true" ;;
  esac
}

for start_dir in "$PWD" "$repo_root/rust"; do
  dir="$start_dir"
  while :; do
    scan_cargo_config "$dir/.cargo/config.toml"
    scan_cargo_config "$dir/.cargo/config"
    [ "$dir" = "/" ] && break
    dir="$(dirname "$dir")"
  done
done
if [ -n "${CARGO_HOME:-}" ]; then
  cargo_home="$CARGO_HOME"
elif [ -n "${HOME:-}" ]; then
  cargo_home="$HOME/.cargo"
else
  cargo_home=""
fi
if [ -n "$cargo_home" ]; then
  scan_cargo_config "$cargo_home/config.toml"
  scan_cargo_config "$cargo_home/config"
fi

has_target_dir_env="false"
raw_target_dir=""
if [ "${CARGO_TARGET_DIR+x}" = "x" ]; then
  [ -n "$CARGO_TARGET_DIR" ] || usage_error "CARGO_TARGET_DIR 가 비어 있습니다"
  has_target_dir_env="true"
  raw_target_dir="$CARGO_TARGET_DIR"
elif [ "${CARGO_BUILD_TARGET_DIR+x}" = "x" ]; then
  [ -n "$CARGO_BUILD_TARGET_DIR" ] || usage_error "CARGO_BUILD_TARGET_DIR 가 비어 있습니다"
  has_target_dir_env="true"
  raw_target_dir="$CARGO_BUILD_TARGET_DIR"
fi

if [ -n "$config_target_dir_file" ] && [ "$has_target_dir_env" = "false" ]; then
  echo "ERROR: $config_target_dir_file 에 build.target-dir 가 있습니다. 래퍼가 산출물 위치를 알 수 있게 CARGO_TARGET_DIR(또는 CARGO_BUILD_TARGET_DIR) 도 같은 위치로 지정하세요." >&2
  exit 1
fi
if [ -n "$config_target_file" ] && [ "${CARGO_BUILD_TARGET+x}" != "x" ]; then
  echo "ERROR: $config_target_file 에 build.target 이 있습니다. 래퍼가 산출물 위치를 알 수 있게 CARGO_BUILD_TARGET 도 같은 triple 로 지정하세요." >&2
  exit 1
fi
if [ "$has_target_dir_env" = "true" ]; then
  case "$raw_target_dir" in
    /*) target_dir="$raw_target_dir" ;;
    *) target_dir="$PWD/$raw_target_dir" ;;
  esac
else
  target_dir="$repo_root/target"
fi
if [ "${CARGO_BUILD_TARGET+x}" = "x" ]; then
  case "$CARGO_BUILD_TARGET" in
    ""|.*|*..*|*[!A-Za-z0-9._-]*)
      usage_error "CARGO_BUILD_TARGET triple 표기가 잘못됐습니다: $(printf '%q' "$CARGO_BUILD_TARGET")"
      ;;
  esac
  target_dir="$target_dir/$CARGO_BUILD_TARGET"
fi
bin="$target_dir/release/klaw-fetch"

# 빌드 결과를 바꾸지만 파일 수정 시각에 드러나지 않는 환경 변수.
build_env_forced=""
for env_name in RUSTFLAGS CARGO_ENCODED_RUSTFLAGS CARGO_BUILD_RUSTFLAGS \
  RUSTC RUSTC_WRAPPER RUSTC_WORKSPACE_WRAPPER \
  CARGO_BUILD_RUSTC CARGO_BUILD_RUSTC_WRAPPER CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER \
  RUSTUP_TOOLCHAIN; do
  if [ -n "${!env_name:-}" ]; then
    build_env_forced="$env_name"
    break
  fi
done
if [ -z "$build_env_forced" ]; then
  while IFS= read -r env_name; do
    case "$env_name" in
      CARGO_PROFILE_RELEASE_*|CARGO_TARGET_*_RUSTFLAGS|CARGO_TARGET_*_LINKER)
        if [ -n "${!env_name:-}" ]; then
          build_env_forced="$env_name"
          break
        fi
        ;;
    esac
  done < <(compgen -e)
fi
if [ "$config_rustflags" = "true" ] && [ -z "$build_env_forced" ]; then
  build_env_forced="cargo 설정 rustflags"
fi

cargo_cmd="${CARGO:-cargo}"
if [ "${CARGO+x}" = "x" ] && [ -z "$CARGO" ]; then
  usage_error "CARGO 가 비어 있습니다"
fi
have_cargo="false"
if command -v "$cargo_cmd" >/dev/null 2>&1 && [ -f "$repo_root/Cargo.toml" ]; then
  have_cargo="true"
fi

bin_exists="false"
if [ -e "$bin" ] || [ -L "$bin" ]; then
  if [ ! -f "$bin" ] || [ ! -x "$bin" ]; then
    echo "ERROR: $bin 이 일반 실행 파일이 아닙니다. 지우거나 고친 뒤 다시 실행하세요." >&2
    exit 1
  fi
  bin_exists="true"
fi

# 신선도는 cargo 지문 판정에 맡긴다. 수정 시각 비교만으로는 같은 시각
# 체크아웃이나 시각 보존 복사에서 낡은 바이너리를 통과시킨다. cargo 를
# 쓸 수 없을 때만 수정 시각(같아도 낡은 것으로 본다)으로 판정하고,
# 빌드 환경 변수가 걸려 있으면 판정할 수 없어 거부한다.
needs_build="false"
build_reason=""
if [ "$have_cargo" = "true" ]; then
  needs_build="true"
  build_reason="cargo 지문 판정"
elif [ "$bin_exists" = "false" ]; then
  echo "ERROR: $bin 이 없고 cargo 도 찾을 수 없습니다." >&2
  exit 1
elif [ -n "$build_env_forced" ]; then
  echo "ERROR: $build_env_forced 가 설정돼 있어 바이너리 신선도를 판정할 수 없고 cargo 도 찾을 수 없습니다. cargo 를 설치하거나 환경 변수를 지우세요." >&2
  exit 1
else
  stat_mtime() {
    stat -c %Y "$1" 2>/dev/null || stat -f %m "$1" 2>/dev/null
  }
  if ! bin_mtime="$(stat_mtime "$bin")" || [ -z "$bin_mtime" ]; then
    echo "ERROR: 바이너리 수정 시각을 확인할 수 없습니다: $bin" >&2
    exit 1
  fi
  stale_path=""
  for src_path in \
    "$repo_root/crates/klaw-fetch/src" \
    "$repo_root/crates/klaw-fetch/Cargo.toml" \
    "$repo_root/crates/klaw-fetch/build.rs" \
    "$repo_root/Cargo.toml" \
    "$repo_root/Cargo.lock" \
    "$repo_root/rust-toolchain.toml" \
    "$repo_root/rust-toolchain" \
    ${config_files[@]+"${config_files[@]}"}
  do
    [ -e "$src_path" ] || continue
    # 프로세스 치환(< <(find ...))은 find 실패 종료 코드를 삼켜 낡은 바이너리를
    # 침묵 실행할 수 있으므로 pipefail 파이프라인으로 종료 코드를 확인한다.
    if ! stale_out="$(
      find "$src_path" -print0 | {
        while IFS= read -r -d '' found_path; do
          if ! found_mtime="$(stat_mtime "$found_path")" || [ -z "$found_mtime" ]; then
            cat >/dev/null
            exit 2
          fi
          if [ "$found_mtime" -ge "$bin_mtime" ]; then
            printf '%s' "$found_path"
            cat >/dev/null
            break
          fi
        done
      }
    )"; then
      echo "ERROR: 소스 신선도를 확인할 수 없습니다: $src_path" >&2
      exit 1
    fi
    if [ -n "$stale_out" ]; then
      stale_path="$stale_out"
      break
    fi
  done
  if [ -n "$stale_path" ]; then
    echo "ERROR: 소스가 바이너리보다 새롭거나 같은 시각인데($stale_path) cargo 를 찾을 수 없습니다. 낡은 바이너리를 실행하지 않습니다." >&2
    exit 1
  fi
fi

if [ "$needs_build" = "true" ]; then
  echo "=== klaw-fetch 릴리즈 빌드 실행 ($build_reason) ===" >&2
  # 동시 빌드는 cargo 자체의 대상 디렉터리 잠금이 직렬화한다.
  # 인증키는 빌드 프로세스에 넘기지 않는다. 빌드 스크립트·proc-macro 가
  # 환경변수를 읽을 수 있어, 키는 수집 바이너리 실행 때만 보인다(#14).
  env -u KLAW_OC -u LAW_OC "$cargo_cmd" build --manifest-path "$repo_root/Cargo.toml" --release -p klaw-fetch
  if [ ! -f "$bin" ] || [ ! -x "$bin" ]; then
    echo "ERROR: 빌드 뒤에도 $bin 이 없습니다. CARGO_TARGET_DIR·CARGO_BUILD_TARGET 설정을 확인하세요." >&2
    exit 1
  fi
fi

cmd=("$bin")
# 대시(-)로 시작하는 값(-- 뒤 스냅샷이나 --reuse-from=-x 등)을 공백으로 떼어 넘기면
# 바이너리 인자 파서(clap)가 플래그로 오인해 거부하므로 --옵션=값 형태로 넘긴다.
add_opt() {
  case "$2" in
    -*) cmd+=("$1=$2") ;;
    *) cmd+=("$1" "$2") ;;
  esac
}
add_opt --snapshot "$snap"
add_opt --base-url "$base_url"
add_opt --rps "$rps"
add_opt --workers "$workers"
if [ "$oc_file_seen" = "true" ]; then
  add_opt --oc-file "$oc_file"
fi
[ -n "$reuse_from" ] && add_opt --reuse-from "$reuse_from"
if [ "$include_nts" = "true" ]; then
  cmd+=(--include-nts)
  [ -n "$nts_rps" ] && add_opt --nts-rps "$nts_rps"
  [ -n "$nts_workers" ] && add_opt --nts-workers "$nts_workers"
  [ -n "$nts_staging" ] && add_opt --nts-staging "$nts_staging"
  [ -n "$nts_max_consec" ] && add_opt --nts-max-consecutive-fails "$nts_max_consec"
fi
if [ "$targets_seen" = "true" ]; then
  add_opt --targets "$targets"
  # 개행 등이 든 값으로 가짜 로그 줄을 만들 수 없게 %q 로 찍는다(스냅샷과 같은 방식).
  scope="targets=$(printf '%q' "$targets")"
else
  add_opt --tier "$tier"
  scope="tier=$(printf '%q' "$tier")"
fi

start_time="$(date -Iseconds 2>/dev/null || date '+%Y-%m-%dT%H:%M:%S%z' 2>/dev/null || date '+%Y-%m-%d %H:%M:%S')"
printf '=== klaw-fetch 시작 %s | 스냅샷=%q | rps=%s | workers=%s | %s | include_nts=%s ===\n' \
  "$start_time" "$snap" "$rps" "$workers" "$scope" "$include_nts"
exec "${cmd[@]}"
