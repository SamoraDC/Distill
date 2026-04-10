#!/usr/bin/env bash
set -euo pipefail

PROJ_DIR="/home/samoradc/SamoraDC/distill"
RESULTS="$PROJ_DIR/benchmark/results-r2"
ORBIT="$PROJ_DIR/target/release/distill"
rm -rf "$RESULTS" && mkdir -p "$RESULTS"

# CRITICAL: run from project root
cd "$PROJ_DIR"

declare -a PROMPTS=(
  "How many Rust source files are in the src/ directory and what are their names? Answer in one line."
  "Read package.json and tell me the NPM package name, version, and what the postinstall script does. Just the facts."
  "In src/lib.rs, find all struct definitions that derive Serialize. List each struct name and its fields. No explanations."
  "How does the init() function in src/lib.rs handle the case when settings already exist and --force is used? Describe the backup and merge logic concisely."
  "Compare the build_stack_plan() and build_recommendations() functions in src/lib.rs. What layers does each cover, how do they differ in logic, and what adapters do they reference? Present findings as a structured comparison."
)
declare -a LABELS=("R2T1_trivial" "R2T2_easy" "R2T3_medium" "R2T4_hard" "R2T5_complex")
declare -a TURNS=(3 3 5 8 10)

echo "=== distill Benchmark — Round 2 ==="
echo "Date: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
echo "CWD: $(pwd)"
echo ""

for i in "${!PROMPTS[@]}"; do
  L="${LABELS[$i]}"
  P="${PROMPTS[$i]}"
  T="${TURNS[$i]}"

  echo "--- $L (max-turns $T) ---"

  echo "  NORMAL..."
  claude -p "$P" --output-format json --max-turns "$T" \
    2>/dev/null > "$RESULTS/${L}_normal.json" || true

  echo "  CC-ORBIT..."
  "$ORBIT" run -- -p "$P" --output-format json --max-turns "$T" \
    2>/dev/null > "$RESULTS/${L}_orbit.json" || true

  echo "  Done."
done

echo ""
echo "=== Round 2 complete ==="
