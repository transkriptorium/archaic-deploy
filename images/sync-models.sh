#!/bin/sh
# Usage: sync-models.sh <archaic-recipes checkout> [--apply]
# Shows how images/models differs from services/models at the checkout's HEAD;
# with --apply, recopies the files and records the commit in models/SOURCE.
set -eu
src=${1:?usage: sync-models.sh <archaic-recipes checkout> [--apply]}
here=$(cd "$(dirname "$0")" && pwd)
files="alto_poly.py bne/img_safe.py bne/pero_compact.py bne/pero_state.py bne/services/layout_service.py bne/services/pero_service.py bne/services/tatr_service.py"
for f in $files; do
  if [ "${2:-}" = "--apply" ]; then cp "$src/services/models/$f" "$here/models/$f"
  else diff -u "$here/models/$f" "$src/services/models/$f" || true; fi
done
[ "${2:-}" = "--apply" ] && git -C "$src" rev-parse HEAD > "$here/models/SOURCE"
exit 0
