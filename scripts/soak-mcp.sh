#!/usr/bin/env bash
# Usage: scripts/soak-mcp.sh <mcp-binary> <data-dir> <label> [cycles]
# install+uninstall cycles (each a full recompute) over a COPY of the store; prints RSS every 5 cycles.
set -u
BIN=$1; DATA=$2; LABEL=$3; PORT=18766
WORK=$(mktemp -d); cp "$DATA/lemmalog-memory.snapshot" "$WORK/"
export HOME=$WORK LEMMALOG_MCP_HTTP=127.0.0.1:$PORT LEMMALOG_MCP_PATH=$WORK/lemmalog-memory.snapshot \
  LEMMALOG_GATE_DIR=$WORK/gates LEMMALOG_GATE_CALIBRATION=$WORK/cal.jsonl LEMMALOG_MCP_LOG_BODIES=0 LEMMALOG_MCP_EVENTS=$WORK/ev.jsonl
"$BIN" >"$WORK/log" 2>&1 & PID=$!
until curl -s -o /dev/null "http://127.0.0.1:$PORT/mcp" -d '{"jsonrpc":"2.0","id":0,"method":"tools/list"}'; do sleep 0.3; done
c() { curl -s "http://127.0.0.1:$PORT/mcp" -H 'content-type: application/json' -d "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"$1\",\"arguments\":$2}}"; }
echo "$LABEL boot rss=$(ps -o rss= -p $PID)KB"
for i in $(seq 1 ${4:-15}); do
  b=$(c lemmalog_install_rules "{\"rules\":\"soak$i(A) :- current(A, \\\"corre_en\\\", B).\"}" | grep -o 'b[0-9]\+' | head -1)
  c lemmalog_uninstall "{\"batch\":\"$b\"}" >/dev/null
  [ $((i%5)) = 0 ] && echo "$LABEL cycle=$i rss=$(ps -o rss= -p $PID)KB feed_note=$(c lemmalog_changes '{"since":0}' | grep -o 'feed truncated[^\\]*' | head -c 60)"
done
kill $PID; wait $PID 2>/dev/null; rm -rf "$WORK"
