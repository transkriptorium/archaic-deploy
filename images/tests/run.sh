#!/bin/sh
# Build each named image (kraken, ...) and run tests/test_<name>.py against it. Usage: tests/run.sh kraken
set -eu
cd "$(dirname "$0")/.."
for n in "$@"; do
  docker build -q -f "$n/Dockerfile" -t "local/deploy-$n:test" . >/dev/null
  IMAGE="local/deploy-$n:test" python3 -I "tests/test_$n.py"
done
