#!/bin/sh
set -eu
agent_root=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
exec cargo run --locked --quiet --manifest-path "$agent_root/Cargo.toml" --package gsm-dev-run -- --workspace "$agent_root"
