#!/usr/bin/env bash
# Benchmark the direnv cache paths. Every implementation under bench/impl/ is
# a command in one hyperfine run per case, and hyperfine owns the comparison,
# the statistics and the exports.
#
#   bench/run.sh
#   RUNS=30 COLD_RUNS=5 bench/run.sh
#   BENCH_REVERSE=1 bench/run.sh        # swap the command order
#   SPAWN_COST=1 bench/run.sh           # also measure the cost of one process
#
# Each implementation directory holds a `direnvrc` and may hold an `env.sh`
# that prints the --env assignments for its commands, such as
# `FLAKE_ENV_BIN=...`. A PATH entry would not survive: the direnv config runs a
# strict shell that rebuilds PATH from the login profile.
set -euo pipefail

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
bench=$repo/bench
work=$repo/target/bench
results=$work/results
runs=${RUNS:-15}
cold_runs=${COLD_RUNS:-3}
eval_runs=${EVAL_RUNS:-5}
spawn_runs=${SPAWN_RUNS:-20}
# Hyperfine compares every command against the first one, so the baseline is
# measured first and the result reads as a speedup.
baseline=${BASELINE:-nix-direnv}
# Hardware counters are Linux-only; the time split is portable and is what
# explains a wall-clock difference.
metrics=${METRICS:-time_wall_clock,time_cpu,time_user,time_system,memory_peak_resident}

impls=()
for dir in "$bench"/impl/*/; do
  [ -f "$dir/direnvrc" ] || continue
  impls+=("$(basename "$dir")")
done
if [ ${#impls[@]} -eq 0 ]; then
  printf 'no implementations under %s/impl\n' "$bench" >&2
  exit 1
fi

ordered=()
for impl in "${impls[@]}"; do
  [ "$impl" = "$baseline" ] && ordered+=("$impl")
done
for impl in "${impls[@]}"; do
  [ "$impl" != "$baseline" ] && ordered+=("$impl")
done
impls=("${ordered[@]}")

if [ -n "${BENCH_REVERSE-}" ]; then
  reversed=()
  for ((i = ${#impls[@]} - 1; i >= 0; i--)); do
    reversed+=("${impls[i]}")
  done
  impls=("${reversed[@]}")
fi

# Drop the previous shell's direnv state; without this the nested runs inherit
# its watches and its environment diff.
unset DIRENV_WATCHES DIRENV_DIFF DIRENV_DIR DIRENV_FILE

rm -rf "$work"
mkdir -p "$results"

# Disposable git checkout. A real project is a git worktree, and git keeps
# .direnv out of the flake source.
fixture=$work/fixture
mkdir -p "$fixture"
cp -R "$bench/fixture/." "$fixture/"
git -C "$fixture" init -q
git -C "$fixture" add -- .
git -C "$fixture" -c user.name=bench -c user.email=bench@localhost commit -qm fixture

# A project with no flake. The cost of this case is direnv alone.
floor=$work/floor
mkdir -p "$floor"
cp "$bench/floor/.envrc" "$floor/.envrc"

environments=()
for impl in "${impls[@]}"; do
  config=$work/config-$impl
  mkdir -p "$config/lib"
  cp "$bench/impl/$impl/direnvrc" "$config/lib/nix-direnv.sh"
  cat >"$config/direnv.toml" <<EOF
[global]
bash_path = "$(command -v bash)"
hide_env_diff = true
log_filter = "^\$"
strict_env = true
warn_timeout = "1m"

[whitelist]
prefix = ["/"]
EOF
  implementation_env=
  if [ -f "$bench/impl/$impl/env.sh" ]; then
    implementation_env=$(bash "$bench/impl/$impl/env.sh")
  fi
  environments+=("DIRENV_CONFIG=$config${implementation_env:+ $implementation_env}")
done

{
  for impl in "${impls[@]}"; do
    printf 'impl:      %s\n' "$impl"
    printf 'impl ver:  %s\n' "$(grep -m1 -o 'NIX_DIRENV_VERSION=[0-9.]*' "$bench/impl/$impl/direnvrc" || echo unknown)"
  done
  printf 'direnv:    %s\n' "$(direnv --version)"
  printf 'nix:       %s\n' "$(nix --version | head -1)"
  printf 'hyperfine: %s\n' "$(hyperfine --version)"
  printf 'host:      %s %s\n' "$(uname -s)" "$(uname -m)"
  printf 'date:      %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
} >"$results/env.txt"

# Control for the hit case. A rebuild here turns every hit number into a cold
# number. Content, not mtime: 3.2.0 touches the gc roots on every hit.
# shellcheck disable=SC2086
env ${environments[0]} direnv exec "$fixture" true >/dev/null
profile_rc=("$fixture"/.direnv/flake-profile*.rc)
before=$(cksum "${profile_rc[0]}")
# shellcheck disable=SC2086
env ${environments[0]} direnv exec "$fixture" true >/dev/null
if [[ $(cksum "${profile_rc[0]}") != "$before" ]]; then
  echo "bench: hit case rebuilt the cache; the hit numbers would be cold" >&2
  exit 1
fi

# One hyperfine run per case, with every implementation as a command, so
# hyperfine reports the comparison and the statistics itself.
group() { # <case> <runs> <warmup> <prepare> <extra env> <dir>
  local case=$1 count=$2 warmup=$3 prepare=$4 extra=$5 dir=$6
  local args=()
  for index in "${!impls[@]}"; do
    args+=(
      --env "${extra}${environments[index]}"
      -n "$case / ${impls[index]}"
      "direnv exec $dir true"
    )
  done
  hyperfine "${args[@]}" --runs "$count" --warmup "$warmup" \
    ${prepare:+--prepare "$prepare"} \
    --metrics "$metrics" \
    --export-json "$results/$case.json" \
    --export-markdown "$results/$case.md"
}

single() { # <case> <runs> <warmup> <prepare> <command>
  local case=$1 count=$2 warmup=$3 prepare=$4 command=$5
  # These commands use `cd`, so they need hyperfine's shell.
  hyperfine -S -n "$case" "$command" --runs "$count" --warmup "$warmup" \
    ${prepare:+--prepare "$prepare"} \
    --metrics "$metrics" \
    --export-json "$results/$case.json" \
    --export-markdown "$results/$case.md"
}

group hit "$runs" 1 "" "" "$fixture"
# The warmup fills the nix eval cache; every timed run still starts without a
# layout directory.
group cold "$cold_runs" 1 "rm -rf $fixture/.direnv" "" "$fixture"
group cold-nocache "$cold_runs" 1 "rm -rf $fixture/.direnv" "FLAKE_ENV_NO_CACHE=1 " "$fixture"
group floor "$runs" 1 "" "" "$floor"

single eval-warm "$eval_runs" 1 "" "cd $fixture && nix print-dev-env --profile $work/pd1"

# Each run appends a comment, so the flake source changes and the nix eval
# cache misses. This is the cost when an edit triggered the rebuild.
single eval-cold "$eval_runs" 0 "printf '# %s\n' \$\$ >> $fixture/flake.nix" \
  "cd $fixture && nix print-dev-env --profile $work/pd2"

# A comment is the edit a formatter or a person makes most often. flake-env's
# key hashes the parsed tokens, so it restores; nix-direnv re-evaluates.
group edit "$cold_runs" 1 "printf '# %s\n' \$(date +%s%N) >> $fixture/flake.nix" "" "$fixture"

# Per-process costs are a property of the host, not a comparison, and every
# command here runs below hyperfine's 5 ms calibration floor. Ask for them with
# SPAWN_COST=1.
if [ -n "${SPAWN_COST-}" ]; then
  hyperfine -S -w 1 --runs "$spawn_runs" \
    -n "baseline (env true)" "env true" \
    -n "direnv version" "direnv version" \
    -n "bash --version" "bash --version" \
    -n "nix --version" "nix --version" \
    -n "sha1sum" "echo x | sha1sum" \
    -n "mktemp -d" "mktemp -d $work/tmp.XXXX" \
    --metrics time_wall_clock:us \
    --export-markdown "$results/spawn.md"
  rm -rf "$work"/tmp.*
fi

printf '\nresults: %s\n' "$results"
