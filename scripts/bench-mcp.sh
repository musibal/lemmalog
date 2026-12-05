#!/usr/bin/env bash
# Usage: scripts/bench-mcp.sh <mcp-binary> <data-dir> [label]
# Starts the MCP on 127.0.0.1:18765 over a COPY of <data-dir>/lemmalog-memory.snapshot and times a fixed call battery.
set -u
BIN=$1; DATA=$2; LABEL=${3:-run}
PORT=18765
WORK=$(mktemp -d)
cp "$DATA/lemmalog-memory.snapshot" "$WORK/"
cp -r "$DATA/gauntlet-scripts" "$WORK/" 2>/dev/null
export HOME=$WORK LEMMALOG_MCP_HTTP=127.0.0.1:$PORT LEMMALOG_MCP_PATH=$WORK/lemmalog-memory.snapshot \
  LEMMALOG_GATE_DIR=$WORK/gates LEMMALOG_GATE_CALIBRATION=$WORK/cal.jsonl LEMMALOG_MCP_LOG_BODIES=0 \
  LEMMALOG_MCP_EVENTS=$WORK/eventos.jsonl LEMMALOG_PROFILE_RUN=${PROFILE:-0}
t0=$(date +%s.%N)
"$BIN" >"$WORK/server.log" 2>&1 &
PID=$!
until curl -s -o /dev/null "http://127.0.0.1:$PORT/mcp" -d '{"jsonrpc":"2.0","id":0,"method":"tools/list"}' 2>/dev/null; do
  kill -0 $PID 2>/dev/null || { echo "server died"; cat "$WORK/server.log"; exit 1; }
  sleep 0.2
done
t1=$(date +%s.%N)
printf '%-8s %-28s %8.0f ms\n' "$LABEL" boot "$(echo "($t1-$t0)*1000" | bc)"
if [ "${PERF:-0}" = 1 ]; then perf record -F 499 -g -p $PID -o ${OUT:-.}/perf-$LABEL.data 2>/dev/null & PERFPID=$!; sleep 1; fi
call() { # name json-args
  local s e out
  s=$(date +%s.%N)
  out=$(curl -s "http://127.0.0.1:$PORT/mcp" -H 'content-type: application/json' \
    -d "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"$1\",\"arguments\":$2}}")
  e=$(date +%s.%N)
  printf '%-8s %-28s %8.0f ms  %s\n' "$LABEL" "$1" "$(echo "($e-$s)*1000" | bc)" \
    "$(echo "$out" | jq -r '.result.content[0].text // .error.message' 2>/dev/null | head -c 90 | tr '\n' ' ')"
}
call lemmalog_query '{"goal":"current(lemmajevgaun, R, O)"}'
call lemmalog_query '{"goal":"n_alcanzados(A, N)"}'
call lemmalog_context '{"query":"cuantos workflows de n8n siguen vivos"}'
call lemmalog_why '{"fact":"current(lemmajevgaun, corre_en, hbd-24)"}'
call lemmalog_commit '{"actor":"bench","evidence":"bench","observe":"bench_e --bench_p[1.0]--> v1"}'
call lemmalog_commit '{"actor":"bench","evidence":"bench","observe":"bench_e --bench_q[1.0]--> v2"}'
call lemmalog_commit '{"actor":"bench","evidence":"bench","retract":"bench_e --bench_q--> v2"}'
call lemmalog_install_rules '{"rules":"bench_r(A, B) :- current(A, \"bench_p\", B)."}'
call lemmalog_what_if '{"facts":"musibal_robot_bridge --llama_rpc[1.0]--> musibal_robot","goal":"n_alcanzados(musibal_app, N)"}'
call lemmalog_query '{"goal":"bench_r(X, Y)"}'
call lemmalog_query '{"goal":"n_alcanzados(musibal_app, N)"}'
printf '%-8s %-28s %8s KB\n' "$LABEL" rss "$(ps -o rss= -p $PID)"
kill $PID; wait $PID 2>/dev/null
[ -n "${PERFPID:-}" ] && { kill -INT $PERFPID; wait $PERFPID 2>/dev/null; }
grep "\[prof\]" "$WORK/server.log" > ${OUT:-.}/prof-$LABEL.log
rm -rf "$WORK"
