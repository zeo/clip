#!/bin/bash
# Runs clip's built web/dist in ceri's own headless engine (the same engine clip.exe embeds, at
# the version Cargo.lock pins) with a stub host serving CLIPS synthetic clips, drives the UI
# through driver.js and prints CPU time and peak RSS for each run. Linux or Windows (Git Bash).
# STILLS=1 gives the first 256 clips a real 640 px still, which the cards then decode and draw.
# ALL=1 ends the workload on Library, All clips, which shows every clip at once.
#   npm run build && tests/engine/run.sh [RUNS=5] [CLIPS=3000] [STILLS=0] [ALL=0]
set -euo pipefail
cd "$(dirname "$0")/../.."
RUNS=${1:-5}
CLIPS=${2:-3000}
STILLS=${3:-0}
ALL=${4:-0}
CERI=$(cargo metadata --locked --format-version 1 | node -e '
  const m = JSON.parse(require("fs").readFileSync(0, "utf8"));
  console.log(require("path").dirname(m.packages.find((p) => p.name === "ceri-engine").manifest_path));')
TARGET=${CERI_TARGET:-target/ceri-engine}
cargo build --release --locked --manifest-path "$CERI/Cargo.toml" --bin ceri-engine --target-dir "$TARGET"
H=$(mktemp -d)
trap 'rm -rf "$H"' EXIT
node tests/engine/harness.mjs web/dist "$H" "$CLIPS" "$STILLS" "$ALL"
TICKS=()
# the scroll over the stills takes another 11 s of the page's clock
for _ in $(seq $((STILLS == 1 ? 200 : 80))); do TICKS+=(--tick 100); done
for _ in $(seq "$RUNS"); do
  python3 -I -c '
import resource, subprocess, sys, time
t = time.perf_counter()
p = subprocess.run(sys.argv[1:], capture_output=True, text=True)
r = resource.getrusage(resource.RUSAGE_CHILDREN)
logs = [l for l in p.stdout.splitlines() if l.startswith("console:")]
print(f"exit={p.returncode} wall={time.perf_counter() - t:.3f}s user={r.ru_utime:.3f}s maxrss={r.ru_maxrss / 1024:.1f}MB", *logs)
' "$TARGET/release/ceri-engine" --input "$H/index.html" --asset-root "$H" --width 1600 --height 900 \
    --output "$H/frame.png" "${TICKS[@]}"
done
