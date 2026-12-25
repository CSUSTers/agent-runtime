#!/usr/bin/env bash
set -eu

if [ -z "${1:-}" ]; then
  echo 'usage: find-text.sh "pattern" [directory]' >&2
  exit 2
fi

grep -RIn --exclude-dir=.git --exclude-dir=target -- "$1" "${2:-/workspace}" | head -n 80
