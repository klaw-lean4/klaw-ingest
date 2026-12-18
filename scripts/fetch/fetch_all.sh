#!/usr/bin/env bash
# law.go.kr Open API 수집 진입점 (#155, #430).
# Rust 단일 수집기(fetch_all_rs.sh -> klaw-fetch)로 위임하며 KLAW_FETCH_TARGETS 환경변수를 호환 지원합니다.
# 국세법령정보시스템 본문은 기본으로 함께 받습니다. 빼려면 --no-nts 를 주세요.
#
#   bash scripts/fetch/fetch_all.sh --oc <인증키> <스냅샷 디렉터리> [rps] [workers]
#   KLAW_OC=<인증키> bash scripts/fetch/fetch_all.sh snap/2026-12-09
#   KLAW_FETCH_TARGETS="law admrul ordin" bash scripts/fetch/fetch_all.sh --oc <인증키> snap/$(date +%F)
#
# KLAW_FETCH_TARGETS 가 설정돼 있는데 비어 있으면 전체 수집으로 넓히지 않고
# 사용법 오류(종료 코드 2)로 거부합니다. --tier/--targets 를 직접 주면 환경변수는 쓰지 않습니다.
set -euo pipefail

# 심볼릭 링크로 실행해도 실제 스크립트 위치를 기준으로 위임 대상을 찾는다.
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

if [ $# -eq 1 ]; then
  case "$1" in
    -h|--help) exec bash "$here/fetch_all_rs.sh" --help ;;
  esac
fi

# --tier/--targets 가 옵션 자리에 직접 왔는지 본다. 값 자리에 같은 문자열이
# 있어도 환경변수 억제로 세지 않으며, 스냅샷 뒤의 문자열도 세지 않는다.
# 잘못된 조합의 최종 판정은 fetch_all_rs.sh 가 한다.
has_scope_flag="false"
unknown_flag="false"
skip_next="false"
positional_started="false"
for arg in "$@"; do
  if [ "$skip_next" = "true" ]; then
    skip_next="false"
    continue
  fi
  if [ "$positional_started" = "true" ]; then
    continue
  fi
  case "$arg" in
    --) positional_started="true" ;;
    --targets|--tier) has_scope_flag="true"; skip_next="true" ;;
    --targets=*|--tier=*) has_scope_flag="true" ;;
    --oc|--oc-file|--reuse-from|--base-url|--nts-rps|--nts-workers|--nts-staging|--nts-max-consecutive-fails)
      skip_next="true"
      ;;
    --oc=*|--oc-file=*|--reuse-from=*|--base-url=*|--nts-rps=*|--nts-workers=*|--nts-staging=*|--nts-max-consecutive-fails=*|--include-nts|--no-nts)
      ;;
    -*)
      # 모르는 옵션은 값을 받는지 알 수 없어 뒤 인자를 위치 인자로 세면
      # --targets 를 놓친다. 환경변수 타깃을 주입하지 않고 위임 대상이
      # 모르는 옵션 자체를 오류로 드러내게 한다.
      unknown_flag="true"
      ;;
    *) positional_started="true" ;;
  esac
done

extra=()
if [ "$has_scope_flag" = "false" ] && [ "$unknown_flag" = "false" ] && [ "${KLAW_FETCH_TARGETS+x}" = "x" ]; then
  norm_targets="$(printf '%s' "$KLAW_FETCH_TARGETS" | tr '[:space:]' ',' | tr -s ',' | sed 's/^,//;s/,$//')"
  if [ -z "$norm_targets" ]; then
    echo "사용법 오류: KLAW_FETCH_TARGETS 가 비어 있습니다. 전체 수집을 원하면 환경변수를 지우세요." >&2
    exit 2
  fi
  deduped_targets=""
  seen_targets=()
  IFS=',' read -r -d '' -a target_items < <(printf '%s\0' "$norm_targets") || true
  for item in "${target_items[@]}"; do
    is_dup="false"
    for seen_item in ${seen_targets[@]+"${seen_targets[@]}"}; do
      [ "$seen_item" = "$item" ] && is_dup="true"
    done
    if [ "$is_dup" = "true" ]; then
      echo "WARN: KLAW_FETCH_TARGETS 중복 타깃 '$item' 은 한 번만 수집합니다." >&2
      continue
    fi
    seen_targets+=("$item")
    if [ -n "$deduped_targets" ]; then
      deduped_targets="$deduped_targets,$item"
    else
      deduped_targets="$item"
    fi
  done
  extra+=(--targets "$deduped_targets")
fi

exec bash "$here/fetch_all_rs.sh" ${extra[@]+"${extra[@]}"} "$@"
