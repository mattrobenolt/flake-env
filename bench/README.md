# Benchmark harness

`bench/run.sh` measures every implementation under `bench/impl/` as a command
inside one hyperfine run per case, so hyperfine prints the comparison, the
statistics and the tables. `just bench` builds the release binary and runs it.

## Cases

| case | what it measures |
| --- | --- |
| `hit` | The cache hit path. The profile and the rc file exist and are current. |
| `cold` | The rebuild path, with `.direnv` deleted before every run. |
| `cold-nocache` | Same, with `FLAKE_ENV_NO_CACHE=1`: flake contents this machine has never evaluated. |
| `floor` | direnv alone, in a project with no flake. The lower bound. |
| `eval-warm` | `nix print-dev-env` with the eval cache warm. |
| `eval-cold` | Same, with the flake source changed before every run. |
| `edit` | A comment is appended to `flake.nix` before every run. flake-env restores from its semantic key; nix-direnv re-evaluates. |

`SPAWN_COST=1 bench/run.sh` also measures the cost of a single process
(`direnv`, `bash`, `nix`, `sha1sum`, `mktemp`) against a `true` baseline. Those
commands run below hyperfine's 5 ms calibration floor, so the numbers are rough.

## Run

```sh
just bench
RUNS=30 COLD_RUNS=5 bench/run.sh
BENCH_REVERSE=1 bench/run.sh   # swap the command order
```

Environment variables:

- `RUNS`: timed runs for `hit` and `floor`. Default 15.
- `COLD_RUNS`: timed runs for `cold` and `cold-nocache`. Default 3.
- `EVAL_RUNS`: timed runs for the eval cases. Default 5.
- `SPAWN_RUNS`: timed runs for `SPAWN_COST` commands. Default 20.
- `BASELINE`: implementation measured first, which hyperfine uses as the
  reference, so the change column reads as a speedup. Default `nix-direnv`.
- `BENCH_REVERSE=1`: run the implementations in reverse order. Hyperfine
  measures one command at a time, so the first command runs on a colder
  machine; this is the check for that bias.
- `METRICS`: hyperfine metric list. Default is wall, CPU, user, system time and
  peak RSS; `all` adds hardware counters, which are Linux-only.

Each case exports `target/bench/results/<case>.json` and `<case>.md`; the
markdown file is hyperfine's summary table. `env.txt` records the tool
versions. The comparison cases run without hyperfine's shell, so the shell
process is not part of the measurement; the eval cases use `cd` and pass `-S`.

## Implementations

A directory under `bench/impl/` needs a `direnvrc`. It may also hold an
`env.sh` that prints the hyperfine `--env` assignments for its commands, such
as `FLAKE_ENV_BIN=...`. A PATH entry will not work: the direnv config runs a
strict shell that rebuilds PATH from the login profile.

## What the numbers do not include

- Fetching and building. Every case assumes the nix store already holds the
  closure.
- Portability. Process start cost dominates several rows, and it differs by an
  order of magnitude between macOS and Linux.

## Fixture

`bench/fixture` is a small flake with one devShell. The size of that devShell
sets the evaluation cost. To measure a different project, replace the fixture.
