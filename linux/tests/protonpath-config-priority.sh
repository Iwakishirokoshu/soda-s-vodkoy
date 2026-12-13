#!/usr/bin/env bash
# Tests that linux.env's PROTONPATH overrides an inherited shell value, while
# other explicitly exported variables keep their existing precedence.
#
#   ./linux/tests/protonpath-config-priority.sh

set -uo pipefail

TESTS_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
COMMON_SH="$TESTS_DIR/../common.sh"

WORK="$(cd "$(mktemp -d)" && pwd -P)"
trap 'rm -rf "$WORK"' EXIT

FAILED=0

fail() {
  printf 'FAIL: %s\n' "$1" >&2
  FAILED=1
}

assert_eq() {
  local what="$1" expected="$2" actual="$3"
  if [[ "$expected" == "$actual" ]]; then
    printf 'ok: %s\n' "$what"
  else
    fail "$what"
    printf '  expected: %s\n  actual:   %s\n' "$expected" "$actual" >&2
  fi
}

run_case() {
  local name="$1" env_proton="$2" config_proton="$3" expected_proton="$4"
  local config_file="${5:-present}"
  local config="$WORK/$name.env" actual

  if [[ "$config_file" == "present" ]]; then
    : > "$config"
    if [[ "$config_proton" != "__UNSET__" ]]; then
      printf 'PROTONPATH="%s"\n' "$config_proton" >> "$config"
    fi
    # WINEPREFIX remains an ordinary caller override; this guards against
    # accidentally changing the precedence of the other preserved variables.
    printf 'WINEPREFIX="%s/config-prefix"\n' "$WORK" >> "$config"
  else
    rm -f "$config"
  fi

  actual="$(
    export HOME="$WORK/home"
    unset XDG_CONFIG_HOME LARP_HOME LARP_LINUX_DATA LARP_LINUX_CACHE
    unset WINEPREFIX PROTONPATH GAMEID VKD3D_CONFIG RADV_EXPERIMENTAL
    export LARP_LINUX_CONFIG="$config"
    export WINEPREFIX="$WORK/env-prefix"
    case "$env_proton" in
      __UNSET__) ;;
      __EMPTY__) export PROTONPATH="" ;;
      *) export PROTONPATH="$env_proton" ;;
    esac
    # shellcheck source=/dev/null
    source "$COMMON_SH"
    larp_load_dirs
    proton="${PROTONPATH-<unset>}"
    [[ -v PROTONPATH && -z "$PROTONPATH" ]] && proton="<empty>"
    printf '%s|%s\n' "$proton" "$WINEPREFIX"
  )"

  assert_eq "$name" "$expected_proton|$WORK/env-prefix" "$actual"
}

SHELL_PROTON="$WORK/environment Proton"
CONFIG_PROTON="$WORK/config Proton - Experimental"

run_case "config-wins-over-shell" \
  "$SHELL_PROTON" "$CONFIG_PROTON" "$CONFIG_PROTON"
run_case "shell-value-survives-when-config-omits-it" \
  "$SHELL_PROTON" __UNSET__ "$SHELL_PROTON"
run_case "missing-config-file-keeps-shell-value" \
  "$SHELL_PROTON" __UNSET__ "$SHELL_PROTON" missing
run_case "config-value-is-used-without-shell-value" \
  __UNSET__ "$CONFIG_PROTON" "$CONFIG_PROTON"
run_case "config-wins-over-empty-shell-value" \
  __EMPTY__ "$CONFIG_PROTON" "$CONFIG_PROTON"
run_case "neither-source-leaves-proton-unset-for-auto-detection" \
  __UNSET__ __UNSET__ "<unset>"

if [[ "$FAILED" -ne 0 ]]; then
  printf '\nprotonpath-config-priority: FAILED\n' >&2
  exit 1
fi
printf '\nprotonpath-config-priority: all passed\n'
