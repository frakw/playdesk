#!/usr/bin/env bash
# Reproducible local benchmark for playdesk-probe (in-app instrumentation) vs raw payload size.
# Run from the repository root:
#   ./bench/run.sh
set -euo pipefail

ITERATIONS="${ITERATIONS:-20}"

echo "== Building release binaries (playdesk + playdesk-probe demo_app)"
cargo build --release -p playdesk
cargo build --release -p playdesk-probe --example demo_app

PLAYDESK="./target/release/playdesk"
DEMO="./target/release/examples/demo_app"

"$DEMO" >/tmp/playdesk-bench-demo.log 2>&1 &
DEMO_PID=$!
trap 'kill "$DEMO_PID" 2>/dev/null || true' EXIT

# Wait for probe pipe to appear
for _ in $(seq 1 40); do
  if "$PLAYDESK" metrics --app demo >/dev/null 2>&1; then
    break
  fi
  sleep 0.1
done

python3 - "$PLAYDESK" "$ITERATIONS" <<'PY'
import statistics, subprocess, sys, time

playdesk = sys.argv[1]
n = int(sys.argv[2])

def bench(label, args):
    times = []
    last_out = b""
    for _ in range(n):
        t0 = time.perf_counter()
        res = subprocess.run([playdesk, *args], capture_output=True, check=True)
        times.append((time.perf_counter() - t0) * 1000.0)
        last_out = res.stdout
    times.sort()
    med = statistics.median(times)
    p95 = times[min(len(times) - 1, int(len(times) * 0.95))]
    size = len(last_out)
    est_tok = max(1, round(size / 4))
    print(f"{label:28s}  median={med:6.2f} ms  p95={p95:6.2f} ms  bytes={size:5d} B  ~{est_tok} tokens")

print(f"\n== Playdesk Probe Local IPC Benchmark ({n} iterations, in-app instrumentation)")
bench("metrics --app demo", ["metrics", "--app", "demo"])
bench("app --app demo tree", ["app", "--app", "demo", "tree"])
bench("app --app demo action", ["app", "--app", "demo", "action", "--name", "navigate", "--args", '{"board":"Bench"}'])
print("\nNote: Measurements cover local capture/IPC transport only (excluding LLM inference time).")
print("Token counts are rough ~4 chars/token estimates on the small demo_app tree; real apps scale with node count.")
PY
