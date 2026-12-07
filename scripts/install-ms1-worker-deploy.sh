#!/bin/sh
# Install the standard supervisor entry point from this reviewed checkout.
set -eu
source_dir=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
bin_dir=${1:-"$HOME/.local/bin"}
install -d -m 0755 "$bin_dir"
install -m 0755 "$source_dir/ms1-worker-deploy.py" "$bin_dir/ms1-worker-deploy.py"
