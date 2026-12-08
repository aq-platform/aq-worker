#!/bin/bash
# usage: run.sh <name> <stub-mode> <prompt> [extra agy args...]
set -u
NAME=$1; MODE=$2; PROMPT=$3; shift 3
R=${RUNROOT:-/tmp/agy-runs}/$NAME; rm -rf $R; mkdir -p $R/home/.gemini/antigravity-cli $R/ws
[ -n "${PREP:-}" ] && bash $PREP $R
PORT=$((20000 + RANDOM % 20000))
if [ -n "${SETTINGS_JSON:-}" ]; then printf '%s\n' "$SETTINGS_JSON"; else printf '%s\n' '{"modelProvider":"gemini"}'; fi > $R/home/.gemini/antigravity-cli/settings.json
STUB_MODE=$MODE python3 -I /tmp/agy-scripts/stub.py $PORT $R/stub.log & SP=$!
sleep 0.5
CAP="aq-gemini-$(head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n')"
cd $R/ws
env -i PATH=/usr/bin:/bin HOME=$R/home TERM=dumb LANG=C.UTF-8 \
  AGY_CLI_DISABLE_AUTO_UPDATE=true GEMINI_API_KEY=$CAP GOOGLE_GEMINI_BASE_URL=http://127.0.0.1:$PORT \
  ${EXTRA_ENV:-} \
  /tmp/agy-research/bin/antigravity -p "$PROMPT" --output-format stream-json "$@" < /dev/null > $R/out.jsonl 2> $R/err.txt
echo "rc=$?" > $R/rc.txt
kill $SP 2>/dev/null; wait $SP 2>/dev/null
grep -rl -- "$CAP" $R/home $R/ws > $R/cap-hits.txt 2>/dev/null
cat $R/rc.txt; echo "cap hits in home/ws: $(wc -l < $R/cap-hits.txt)"
