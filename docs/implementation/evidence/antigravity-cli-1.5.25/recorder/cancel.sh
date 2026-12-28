#!/bin/bash
# usage: cancel.sh <name> <signal>
NAME=$1; SIG=$2
R=/srv/agy-runs/$NAME; rm -rf $R; mkdir -p $R/home/.gemini/antigravity-cli $R/ws
echo '{"modelProvider":"gemini","permissions":{"allow":["command(*)"]}}' > $R/home/.gemini/antigravity-cli/settings.json
PORT=$((20000 + RANDOM % 20000))
STUB_MODE=tool STUB_HANG_AFTER_TOOL=1 STUB_CALL='{"name":"run_command","args":{"CommandLine":"sleep 300","toolSummary":"long","WaitMsBeforeAsync":500}}' python3 -I /tmp/agy-scripts/stub.py $PORT $R/stub.log & SP=$!
sleep 0.5
cd $R/ws
env -i PATH=/usr/bin:/bin HOME=$R/home TERM=dumb AGY_CLI_DISABLE_AUTO_UPDATE=true GEMINI_API_KEY="aq-gemini-$(head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n')" GOOGLE_GEMINI_BASE_URL=http://127.0.0.1:$PORT \
  setsid /tmp/agy-research/bin/antigravity -p "STUB_TOOL" --output-format stream-json --mode accept-edits < /dev/null > $R/out.jsonl 2> $R/err.txt & AP=$!
for i in $(seq 1 100); do grep -q '"hang"' $R/stub.log 2>/dev/null && break; sleep 0.2; done
sleep 1
echo "agy pid $AP pgid $(ps -o pgid= -p $AP)"; ps -eo pid,ppid,pgid,args --forest | grep -E "antigravity|sleep 300" | grep -v grep > $R/ps-before.txt; cat $R/ps-before.txt | cut -c1-160
T0=$(date +%s.%N); kill -$SIG -- -$AP; wait $AP; RC=$?; T1=$(date +%s.%N)
echo "rc=$RC elapsed=$(python3 -c "print(round($T1-$T0,2))")s"
sleep 1; echo "-- after:"; ps -eo pid,ppid,pgid,args | grep -E "antigravity|sleep 300" | grep -v grep | cut -c1-160 > $R/ps-after.txt; cat $R/ps-after.txt
kill $SP 2>/dev/null
tail -n 3 $R/out.jsonl | cut -c1-600; tail -c 300 $R/err.txt
