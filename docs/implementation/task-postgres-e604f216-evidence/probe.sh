#!/usr/bin/env bash
# Exercises the fixed task-PostgreSQL scripts in the sandbox this runs in.
# Usage: probe.sh PG_BINDIR [LD_LIBRARY_PATH]   (run as the sandbox's task user)
# It uses /run/aq-postgres like the real tmpfs and removes it at the end.
set -uo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
src="$here/../../../crates/aq-sandbox-archive/src"
bindir="${1:?PostgreSQL bin directory}"
export PATH="$bindir:$PATH" LD_LIBRARY_PATH="${2:-}"
root=/run/aq-postgres
tmp="$(mktemp -d)"
fresh() { rm -rf "$root" && mkdir -m 1777 "$root"; }
stop() { [ -f "$root/data/postmaster.pid" ] && unshare --user pg_ctl -D "$root/data" -m fast -w stop >/dev/null; }

echo "== identity"
date -u +%FT%TZ
echo "task user: $(id) uid_map: $(tr -s ' ' <"/proc/self/uid_map" | tr '\n' ';')"
grep -E '^(CapEff|NoNewPrivs)' /proc/self/status | tr -s '\t' ' '
sha256sum "$src/task-postgres.sh" "$src/task-postgres-gate.sh" | sed "s#$src/##"
postgres --version; psql --version

echo "== A. real gate here (expect 95 at once on a single-UID sandbox)"
fresh
start=$(date +%s%N)
/bin/bash -c "$(cat "$src/task-postgres-gate.sh")" aq-task-postgres 'echo harness-ran'
echo "rc=$? after $(( ($(date +%s%N) - start) / 1000000 )) ms"

echo "== B. unchanged setup as the sandbox root (expect status 95: never as root)"
fresh
bash "$src/task-postgres.sh"; echo "rc=$? status=$(cat "$root/status")"

echo "== C. multi-UID path: setup as a non-root account, gate, harness SQL round-trip"
fresh
printf '0 1000 1\n1 100000 65536\n' >"$tmp/uid_map"   # what a multi-UID daemon maps
sed -e "s#/proc/self/uid_map#$tmp/uid_map#" -e "s#/aq/private/material#$tmp/material#" \
  "$src/task-postgres-gate.sh" >"$tmp/gate.sh"
# The database account stand-in: an unprivileged child user namespace (euid 65534),
# since this single-UID sandbox cannot switch to the agent UID.
unshare --user bash "$src/task-postgres.sh"
echo "setup rc=$? status=$(cat "$root/status")"
export PGHOST=127.0.0.1 PGPORT=5432 PGUSER=postgres PGDATABASE=postgres \
  DATABASE_URL=postgres://postgres:test@127.0.0.1:5432/postgres
cat >"$tmp/probe.sql" <<'SQL'
CREATE TABLE probe(n int);
INSERT INTO probe VALUES (42);
SELECT n, current_user, inet_server_addr(), current_setting('listen_addresses') FROM probe;
SELECT count(*) AS user_databases FROM pg_database WHERE datname NOT IN ('postgres', 'template0', 'template1');
SQL
/bin/bash -c "$(cat "$tmp/gate.sh")" aq-task-postgres "psql \"\$DATABASE_URL\" -XAt -f $tmp/probe.sql"
echo "gate rc=$?"
echo "server process owner seen by the task user: $(stat -c %u "/proc/$(head -1 "$root/data/postmaster.pid")")"

echo "== D. cleanup"
stop; rm -rf "$root" "$tmp"
pgrep -x postgres >/dev/null && echo "postgres still running" || echo "no postgres process"
[ -e "$root" ] && echo "$root remains" || echo "$root removed"
(exec 3<>/dev/tcp/127.0.0.1/5432) 2>/dev/null && echo "port 5432 open" || echo "port 5432 closed"
