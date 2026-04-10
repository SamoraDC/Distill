#!/usr/bin/env bash
set -euo pipefail

PROJ_DIR="/home/samoradc/SamoraDC/distill"
RESULTS="$PROJ_DIR/benchmark/results"
ORBIT="$PROJ_DIR/target/release/distill"
rm -rf "$RESULTS" && mkdir -p "$RESULTS"

# Prompts and max-turns per test
declare -a PROMPTS=(
  "What is the license of this project? Answer in one line."
  "Read Cargo.toml and list all dependencies with their versions. Just the list, nothing else."
  "List all public functions exported from src/lib.rs with their signatures. Just the function signatures, no explanations."
  "Explain how the doctor() function in src/lib.rs works: what does it detect, what warnings does it generate, and what does it return? Be concise, max 10 lines."
  "Analyze the entire adapter registry in src/lib.rs. For each adapter, tell me: name, layer, role, and install_command. Present as a markdown table."
)
declare -a LABELS=("T1_trivial" "T2_easy" "T3_medium" "T4_hard" "T5_complex")
declare -a TURNS=(3 3 5 5 8)

for i in "${!PROMPTS[@]}"; do
  L="${LABELS[$i]}"
  P="${PROMPTS[$i]}"
  T="${TURNS[$i]}"

  echo "=== $L (max-turns $T) ==="

  echo "  NORMAL..."
  claude -p "$P" --output-format json --max-turns "$T" \
    2>/dev/null > "$RESULTS/${L}_normal.json" || true

  echo "  CC-ORBIT..."
  "$ORBIT" run -- -p "$P" --output-format json --max-turns "$T" \
    2>/dev/null > "$RESULTS/${L}_orbit.json" || true

  echo "  Done."
done

echo ""
echo "=== Extracting metrics ==="

for L in "${LABELS[@]}"; do
  for MODE in normal orbit; do
    FILE="$RESULTS/${L}_${MODE}.json"
    if [ ! -s "$FILE" ]; then
      echo "$L $MODE: EMPTY FILE"
      continue
    fi

    # Extract the "result" line which contains total metrics
    RESULT=$(grep '"type":"result"' "$FILE" | head -1)
    if [ -z "$RESULT" ]; then
      echo "$L $MODE: NO RESULT LINE"
      continue
    fi

    COST=$(echo "$RESULT" | python3 -c "import sys,json; d=json.loads(sys.stdin.read()); print(d.get('total_cost_usd', 'N/A'))")
    DURATION=$(echo "$RESULT" | python3 -c "import sys,json; d=json.loads(sys.stdin.read()); print(d.get('duration_ms', 'N/A'))")
    INPUT=$(echo "$RESULT" | python3 -c "import sys,json; d=json.loads(sys.stdin.read()); u=d.get('usage',{}); print(u.get('input_tokens', 'N/A'))")
    OUTPUT=$(echo "$RESULT" | python3 -c "import sys,json; d=json.loads(sys.stdin.read()); u=d.get('usage',{}); print(u.get('output_tokens', 'N/A'))")
    CACHE_READ=$(echo "$RESULT" | python3 -c "import sys,json; d=json.loads(sys.stdin.read()); u=d.get('usage',{}); print(u.get('cache_read_input_tokens', 'N/A'))")
    CACHE_CREATE=$(echo "$RESULT" | python3 -c "import sys,json; d=json.loads(sys.stdin.read()); u=d.get('usage',{}); print(u.get('cache_creation_input_tokens', 'N/A'))")
    TURNS_USED=$(echo "$RESULT" | python3 -c "import sys,json; d=json.loads(sys.stdin.read()); print(d.get('num_turns', 'N/A'))")
    STOP=$(echo "$RESULT" | python3 -c "import sys,json; d=json.loads(sys.stdin.read()); print(d.get('stop_reason', d.get('terminal_reason', 'N/A')))")

    echo "$L|$MODE|$COST|$DURATION|$INPUT|$OUTPUT|$CACHE_READ|$CACHE_CREATE|$TURNS_USED|$STOP"
  done
done
