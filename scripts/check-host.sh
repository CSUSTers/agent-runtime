#!/usr/bin/env bash
# Checks whether this machine can run commands in the namespace sandbox, see docs/deployment.md.
# Reads only and needs no root. After the start, /v1/status has the exact reason of a problem.
#
#   scripts/check-host.sh            for docker compose
#   scripts/check-host.sh --systemd  for a unit of systemd
set -u

mode=${1:-}
failed=0
problem() {
  echo "problem: $1"
  failed=1
}
ok() { echo "ok: $1"; }
sysctl_value() { cat "/proc/sys/$1" 2> /dev/null || echo missing; }

if [ "$(uname -s)" != Linux ]; then
  problem 'this is not Linux'
  exit 1
fi

release=$(uname -r)
if [ "$(printf '%s\n' 5.14 "$release" | sort -V | head -n 1)" = 5.14 ]; then
  ok "kernel $release"
else
  problem "kernel $release is older than 5.14"
fi

[ "$(uname -m)" = x86_64 ] || echo "note: nobody has tested $(uname -m)"

if [ "$(stat -fc %T /sys/fs/cgroup 2> /dev/null)" = cgroup2fs ]; then
  ok 'cgroup v2'
else
  problem '/sys/fs/cgroup is not cgroup v2'
fi

if [ "$(sysctl_value user/max_user_namespaces)" = 0 ] ||
  [ "$(sysctl_value kernel/unprivileged_userns_clone)" = 0 ]; then
  problem 'users cannot create user namespaces, see sysctl user.max_user_namespaces and kernel.unprivileged_userns_clone'
else
  ok 'user namespaces'
fi

if [ "$(cat /sys/module/apparmor/parameters/enabled 2> /dev/null)" = Y ]; then
  if [ "$mode" != --systemd ]; then
    echo 'note: AppArmor is enabled. Load deploy/apparmor/agent-runtime and set DEPLOY_APPARMOR_PROFILE=agent-runtime'
  elif [ "$(sysctl_value kernel/apparmor_restrict_unprivileged_userns)" = 1 ]; then
    echo 'note: AppArmor restricts user namespaces. agent-runtime-exec needs the profile in docs/deployment.md'
  fi
fi

if [ "$mode" != --systemd ]; then
  version=$(docker version --format '{{.Server.Version}}' 2> /dev/null)
  if [ -z "$version" ]; then
    problem 'cannot ask Docker for its version'
  elif [ "${version%%.*}" -ge 28 ]; then
    ok "Docker $version"
  else
    problem "Docker $version is older than 28 and has no writable-cgroups"
  fi
  if docker compose version > /dev/null 2>&1; then
    ok 'docker compose'
  else
    problem 'the compose plugin of Docker is missing'
  fi
fi

exit "$failed"
