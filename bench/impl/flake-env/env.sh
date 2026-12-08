# --env assignments for this implementation's benchmark commands. Each command
# line carries its own environment because the direnv config runs a strict
# shell that rebuilds PATH; only explicit variables survive.
repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)
printf 'FLAKE_ENV_BIN=%s' "$repo/target/release/flake-env"
