#!/usr/bin/env bash
# Run inside an opt-in sandbox after admission and PostgreSQL readiness.
set -euo pipefail
if [ "$#" -lt 4 ]; then
  echo 'usage: verify-sandbox-git-postgres.sh HEAD BASE -- VERIFIER [ARGS...]' >&2
  exit 2
fi
head=$1
base=$2
shift 2
[[ "$head" =~ ^[0-9a-f]{40}$ && "$base" =~ ^[0-9a-f]{40}$ && "$1" = -- ]]
shift
[ "$#" -gt 0 ]
source=/aq/git-source
git_source() { git -c safe.directory="$source" --git-dir="$source" "$@"; }
[ "$(git_source rev-parse refs/heads/head)" = "$head" ]
[ "$(git_source rev-parse refs/heads/base)" = "$base" ]
[ "$(git_source for-each-ref --format='%(refname)')" = $'refs/heads/base\nrefs/heads/head' ]
[ -z "$(git_source remote)" ]
git_source fsck --full
awk '$5 == "/aq/git-source" && $6 ~ /(^|,)ro(,|$)/ { found = 1 }
     END { exit !found }' /proc/self/mountinfo
# Prove filesystem refusal as well as the absence of configured push authority.
if git_source update-ref refs/heads/aq-write-probe "$head"; then
  echo 'Git source accepted a write' >&2
  exit 1
fi
agent_uid=$(id -u agent)
runner_uid=$(id -u runner)
[[ "$agent_uid" -ne 0 && "$runner_uid" -ne 0 && "$agent_uid" -ne "$runner_uid" ]]
for mapped_uid in "$agent_uid" "$runner_uid"; do
  awk -v u="$mapped_uid" '$1 <= u && u < $1 + $3 { found = 1 }
      END { exit !found }' /proc/self/uid_map
done
cat /proc/self/uid_map
[ "$(stat -c '%u %a' /run/aq-postgres/data)" = "$agent_uid 700" ]
: "${DATABASE_URL:?task PostgreSQL was not provisioned}"
version=$(psql "$DATABASE_URL" -XAt -v ON_ERROR_STOP=1 -c 'SHOW server_version_num')
[[ "$version" =~ ^17[0-9]{4}$ ]]
[ "$(psql "$DATABASE_URL" -XAt -v ON_ERROR_STOP=1 -c 'SELECT 1')" = 1 ]
checkout=$(mktemp -d /tmp/aq-pinned-verifier.XXXXXXXX)
trap 'rm -rf "$checkout"' EXIT
# No hard links to the read-only source, and no node repository in alternates.
git -c safe.directory="$source" clone --no-local "$source" "$checkout"
git -C "$checkout" checkout --detach "$head"
[[ "$(git -C "$checkout" rev-parse refs/remotes/origin/base)" = "$base" ]]
git -C "$checkout" update-ref refs/heads/base "$base"
if git -c safe.directory="$source" -C "$checkout" push origin HEAD:refs/heads/aq-write-probe; then
  echo 'Git source accepted a push' >&2
  exit 1
fi
export CARGO_TARGET_DIR=/tmp/aq-target
export CARGO_HOME=/tmp/aq-cargo
printf 'verifier head=%s base=%s PostgreSQL=%s\n' "$head" "$base" "$version"
cd "$checkout"
"$@"
