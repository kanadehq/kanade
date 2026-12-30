#!/usr/bin/env bash
# Contain the hosted canary even if its userspace supervisor is killed.
set -euo pipefail

mode=$1
scope=$2
shift 2
[[ "$scope" =~ ^/sys/fs/cgroup/kanade-gate3-[0-9]+-[0-9]+(-probe|-rotation|-switchover)?$ ]]

enter_scope() {
  sudo mkdir -- "$scope" &&
    test -f "$scope/cgroup.kill" &&
    sudo tee "$scope/cgroup.procs" <<< "$$" >/dev/null
}

case "$mode" in
  enter)
    if [[ "$scope" == *-rotation || "$scope" == *-switchover ]]; then
      if ! enter_scope >/dev/null 2>&1; then
        echo 'Gate 4 failed: stage=prepare_workspace reason=supervision_unavailable' >&2
        exit 1
      fi
    else
      enter_scope
    fi
    exec "$@"
    ;;
  cleanup)
    [[ -d "$scope" ]] || exit 0
    # The kernel kills and excludes concurrent forks in the entire cgroup,
    # including processes in separate sessions. Wait for no live processes
    # before the caller deletes fixture state.
    sudo tee "$scope/cgroup.kill" <<< 1 >/dev/null
    for _ in {1..50}; do
      if grep -qx 'populated 0' "$scope/cgroup.events"; then
        sudo rmdir -- "$scope"
        exit 0
      fi
      sleep 0.1
    done
    printf 'Gate 3 cgroup still populated after forced cleanup\n' >&2
    exit 1
    ;;
  *) exit 2 ;;
esac
