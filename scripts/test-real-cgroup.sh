#!/usr/bin/env bash
# Runs the ignored tests of tests/linux_cgroup.rs in a real delegated cgroup v2 subtree.
#
#   scripts/test-real-cgroup.sh            uses the systemd instance of the current user
#   scripts/test-real-cgroup.sh --system   uses the system instance through sudo (CI)
#
# Needs jq and systemd-run. The test binary has to be started inside the delegated cgroup:
# a directory that was only chowned to the user does not allow moving processes into it.
set -euo pipefail

if [ "${1:-}" != --inside ]; then
  cd "$(dirname "$0")/.."
  if [ "${1:-}" = --system ]; then
    systemd_run=(sudo systemd-run --uid="$(id -u)" --gid="$(id -g)")
  else
    systemd_run=(systemd-run --user)
  fi
  bin=$(cargo test --locked --no-run --test linux_cgroup --message-format=json |
    jq -r 'select(.reason == "compiler-artifact" and .target.name == "linux_cgroup") | .executable')
  # Neither sudo nor systemd-run passes the environment on.
  for name in AGENT_RUNTIME_TEST_REQUIRE_PROOT AGENT_RUNTIME_TEST_REQUIRE_NAMESPACE; do
    if [ -v "$name" ]; then
      systemd_run+=(--setenv="$name=${!name}")
    fi
  done
  # The aggregate topology test expects exactly these limits.
  exec "${systemd_run[@]}" --wait --pipe --collect --working-directory="$PWD" \
    -p Delegate=yes -p CPUQuota=200% -p MemoryMax=1G -p MemorySwapMax=0 -p TasksMax=512 \
    bash scripts/test-real-cgroup.sh --inside "$bin"
fi

aggregate=/sys/fs/cgroup$(sed -n 's/^0:://p' /proc/self/cgroup)
mkdir "$aggregate/service" "$aggregate/commands"
echo $$ > "$aggregate/service/cgroup.procs"
echo "+cpu +memory +pids" > "$aggregate/cgroup.subtree_control"
echo "+cpu +memory +pids" > "$aggregate/commands/cgroup.subtree_control"

export AGENT_RUNTIME_TEST_CGROUP_AGGREGATE_ROOT=$aggregate
export AGENT_RUNTIME_TEST_CGROUP_ROOT=$aggregate/commands
# One thread: recover_stale() in one test removes the command cgroups of the others.
exec "$2" --ignored --test-threads=1
