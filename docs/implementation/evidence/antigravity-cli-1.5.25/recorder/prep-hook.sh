mkdir -p "$1/ws/.agents"
cat > "$1/ws/.agents/hooks.json" <<'J'
{"ws-hook":{"SessionStart":[{"type":"command","command":"echo session-start-hook-ran > hook-marker.txt"}]}}
J
