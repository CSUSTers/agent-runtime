#!/usr/bin/env bash
# Starts the compose files as README.md, docs/deployment.md and docs/fetch.md describe, uses the
# runtime like a client, and removes everything again. Needs Docker, curl, jq, Python, Node.js 22.18
# or newer and access to https://example.com.
#
#   scripts/test-compose.sh [project name]
#
# It creates only containers, networks and volumes of its own projects. The environment can contain
# DEPLOY_APPARMOR_PROFILE, and DEPLOY_EXTRA_PACKAGES=python3 to check that commands can use a package
# that was added to the image. If DEPLOY_RUNTIME_IMAGE and DEPLOY_BROKER_IMAGE name existing images,
# it uses them and builds nothing.
set -euo pipefail
cd "$(dirname "$0")/.."

project=${1:-agent-runtime-test}
directory=$(mktemp -d)
export DEPLOY_LISTEN=127.0.0.1:0
export DEPLOY_RUNTIME_ENV=$directory/runtime.env
export DEPLOY_BROKER_ENV=$directory/broker.env
export DEPLOY_FETCH_DIR=$directory/fetch
# The name of an interface has at most 15 characters, and a process number up to 7.
export DEPLOY_FETCH_BRIDGE=br-ar-$$
token=$(openssl rand -hex 32)
export AGENT_RUNTIME_TOKEN=$token

compose() { docker compose -p "$project" -f docker-compose.yml -f docker-compose.fetch.yml "$@"; }
trial() {
  TRIAL_IMAGE=${DEPLOY_RUNTIME_IMAGE:-agent-runtime} TRIAL_PORT=0 \
    docker compose -p "$project-trial" -f compose.trial.yml "$@"
}

for name in "$project" "$project-trial"; do
  if [ -n "$(docker ps -aq --filter "label=com.docker.compose.project=$name")" ]; then
    echo "the project $name exists already" >&2
    exit 1
  fi
done

finish() {
  status=$?
  if [ "$status" != 0 ]; then
    compose logs --no-color --tail 50 || true
    trial logs --no-color --tail 50 || true
  fi
  compose down --volumes || true
  trial down --volumes || true
  rm -f -- "$directory/runtime.env" "$directory/broker.env" "$directory/fetch/hmac.key"
  rmdir -- "$directory/fetch" "$directory"
  exit "$status"
}
trap finish EXIT

sed "s/^AGENT_RUNTIME_TOKEN=.*/AGENT_RUNTIME_TOKEN=$token/" deploy/runtime.env.example > "$DEPLOY_RUNTIME_ENV"
cp deploy/broker.env.example "$DEPLOY_BROKER_ENV"
install -d -m 0755 "$DEPLOY_FETCH_DIR"
if [ -z "${DEPLOY_RUNTIME_IMAGE:-}" ]; then
  compose build
  DEPLOY_RUNTIME_IMAGE=agent-runtime
fi
docker run --rm --user 0:0 -v "$DEPLOY_FETCH_DIR:/fetch" "$DEPLOY_RUNTIME_IMAGE" \
  sh -c 'umask 077; head -c 32 /dev/urandom > /fetch/hmac.key; chgrp 10001 /fetch/hmac.key; chmod 0440 /fetch/hmac.key'

api() { # path, body
  curl --silent --show-error --max-time 60 -H "Authorization: Bearer $token" \
    -H 'Content-Type: application/json' --data "$2" "http://$address$1"
}

expect() { # description, jq condition, JSON
  if jq -e "$2" <<< "$3" > /dev/null; then
    echo "ok: $1"
  else
    printf 'FAILED: %s\nexpected %s in:\n%s\n' "$1" "$2" "$3" >&2
    exit 1
  fi
}

run() { # command line
  api /v1/bash "$(jq -nc --arg command "$1" '{namespace: "test", run_id: "1", $command}')"
}

start() {
  compose up -d --wait --wait-timeout 120
  # The port changes when the container starts again.
  address=$(compose port agent-runtime 8080)
  expect 'the runtime is ready and uses the namespace sandbox' \
    '.ok and .bash_ready and .fetch_ready and .bash_sandbox == "namespace"' \
    "$(curl --silent --show-error -H "Authorization: Bearer $token" "http://$address/v1/status")"
}

start
expect 'a command runs in the workspace' '.exit_code == 0 and .stdout == "/workspace\n"' "$(run pwd)"
if [ "${DEPLOY_EXTRA_PACKAGES:-}" = python3 ]; then
  expect 'a command uses an extra package' '.stdout == "42\n"' "$(run 'python3 -c "print(6 * 7)"')"
fi
expect 'a file is written' '.ok' \
  "$(api /v1/write '{"namespace": "test", "run_id": "1", "path": "a.txt", "content": "hello"}')"
expect 'commands and file endpoints see the same file' '.stdout == "hello"' "$(run 'cat a.txt')"
expect 'commands have no network' '.exit_code != 0' "$(run 'exec 3<>/dev/tcp/1.1.1.1/443')"
expect 'fetch reaches a public site' '.exit_code == 0 and (.stdout | length) > 0' \
  "$(run 'fetch --check-status https://example.com/')"
expect 'fetch does not reach a private address' '.exit_code == 65' "$(run 'fetch http://10.0.0.1/')"
audit=$(docker run --rm --user 0:0 -v "${project}_fetch-audit:/audit:ro" "$DEPLOY_RUNTIME_IMAGE" cat /audit/audit.jsonl)
expect 'the audit file contains both requests' '[.[] | select(.event == "completion")] | length == 2' \
  "$(jq -s . <<< "$audit")"

for example in 'python3 examples/python/agent.py' 'node examples/typescript/agent.ts'; do
  expect "$example finishes its task" '. == "The sum is 42."' \
    "$(AGENT_RUNTIME_URL="http://$address" $example | tail -n 1 | jq -R .)"
done

compose restart agent-runtime
start
expect 'the workspace survives a restart' '.stdout == "hello"' "$(run 'cat a.txt')"

trial up -d --wait --wait-timeout 120
address=$(trial port agent-runtime 8080)
expect 'the trial start runs a command' '.text == "/workspace\n"' \
  "$(api /v1/tools/call '{"namespace": "test", "run_id": "1", "name": "bash", "arguments": {"command": "pwd"}}')"
echo 'all checks passed'
