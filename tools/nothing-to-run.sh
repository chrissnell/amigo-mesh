#!/usr/bin/env bash
# Usage: nothing-to-run.sh STEP REASON. Makes a step with nothing to do easy to see.
set -euo pipefail
echo "NOTHING TO RUN: $1: $2"
mkdir -p "$(dirname "${NOT_RUN:-target/not-run.txt}")"
echo "$1: $2" >>"${NOT_RUN:-target/not-run.txt}"
