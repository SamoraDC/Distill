#!/usr/bin/env bash
# distill benchmark: Normal Claude Code vs distill lean mode
# Measures tokens (input, output, cache) and response quality for 5 prompts

set -euo pipefail

PROJ_DIR="/home/samoradc/SamoraDC/distill"
BENCH_DIR="$PROJ_DIR/benchmark"
RESULTS_DIR="$BENCH_DIR/results"
DISTILL="$PROJ_DIR/target/release/distill"

mkdir -p "$RESULTS_DIR"

# 5 prompts with increasing complexity
PROMPTS=(
  # T1 - Trivial: Simple question about the project
  "What is the license of this project? Answer in one line."

  # T2 - Easy: Read a specific file and extract info
  "Read Cargo.toml and list all dependencies with their versions. Just the list, nothing else."

  # T3 - Medium: Analyze code structure
  "List all public functions exported from src/lib.rs with their signatures. Just the function signatures, no explanations."

  # T4 - Hard: Cross-file analysis
  "Explain how the doctor() function in src/lib.rs works: what does it detect, what warnings does it generate, and what does it return? Be concise."

  # T5 - Complex: Multi-step reasoning
  "Analyze the entire adapter registry in src/lib.rs. For each adapter, tell me: name, layer, whether it is currently installed on this system, and what conflict class it belongs to. Present as a table."
)

LABELS=("T1_trivial" "T2_easy" "T3_medium" "T4_hard" "T5_complex")

echo "=== distill Benchmark ==="
echo "Date: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
echo "Project: $PROJ_DIR"
echo ""

for i in "${!PROMPTS[@]}"; do
  LABEL="${LABELS[$i]}"
  PROMPT="${PROMPTS[$i]}"

  echo "--- Test $LABEL ---"
  echo "Prompt: ${PROMPT:0:80}..."

  # Run NORMAL (claude -p with JSON output)
  echo "  Running NORMAL..."
  NORMAL_OUT="$RESULTS_DIR/${LABEL}_normal.json"
  timeout 120 claude -p "$PROMPT" \
    --output-format json \
    --max-turns 1 \
    --no-input \
    2>/dev/null > "$NORMAL_OUT" || echo '{"error":"timeout or failure"}' > "$NORMAL_OUT"

  # Run CC-ORBIT (lean mode with JSON output)
  echo "  Running CC-ORBIT..."
  ORBIT_OUT="$RESULTS_DIR/${LABEL}_orbit.json"
  timeout 120 "$DISTILL" run -- -p "$PROMPT" \
    --output-format json \
    --max-turns 1 \
    --no-input \
    2>/dev/null > "$ORBIT_OUT" || echo '{"error":"timeout or failure"}' > "$ORBIT_OUT"

  echo "  Done."
  echo ""
done

echo "=== All tests complete ==="
echo "Results in: $RESULTS_DIR"
