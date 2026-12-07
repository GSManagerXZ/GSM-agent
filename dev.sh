#!/bin/sh
set -eu
agent_root=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
cd -- "$agent_root"
exec cargo run --locked --quiet --release --target host-tuple --package gsm-dev-run -- --workspace "$agent_root" "$@"
