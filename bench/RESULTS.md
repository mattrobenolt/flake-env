# Results

`just bench` measures both implementations as commands in one hyperfine run
per case, so the comparison and its spread come from hyperfine. Two hosts have
numbers here, a NixOS machine and a Mac. Compare rows within a host only: the
floor row moves with the host and explains most of the difference.

## aarch64 Linux

Measured on the NixOS host (aarch64, Nix 2.36.0, direnv 2.38.2, hyperfine
2.0.0). flake-env is the release build; the debug build is about 1 ms slower
per row. `bench/impl/nix-direnv` is upstream 3.2.0, unmodified. Run from inside
the dev shell, so every row includes the same direnv overhead.

### Harness

Means ± σ from hyperfine's own markdown export. Each case is one hyperfine run
with the two implementations as commands, so the spread and the relative
comparison are hyperfine's. nix-direnv is measured first because hyperfine
compares against the first command, so its change column reads as flake-env
being faster.

| case | nix-direnv | flake-env |
| --- | ---: | ---: |
| `hit` (cache hit) | 51.8 ± 1.0 ms | 24.5 ± 0.4 ms |
| `cold` (`.direnv` deleted) | 254.1 ± 3.7 ms | 24.9 ± 0.3 ms |
| `cold-nocache` (same, shared cache off) | 255.6 ± 2.6 ms | 92.4 ± 2.8 ms |
| `floor` (direnv alone) | 17.3 ± 0.4 ms | 17.0 ± 0.3 ms |
| `eval-warm` (`nix print-dev-env`) | 65.4 ± 1.9 ms | — |
| `eval-cold` (semantic source change) | 359.1 ± 12.5 ms | — |
| `edit` (comment appended) | 2177 ± 25 ms | 26.0 ± 0.4 ms |

The eval cases run a single command, since both implementations call the same
`nix print-dev-env`.

The floor row is the control for ordering bias: 0.3 ms apart, so a row is
comparable across implementations.

Above its own floor, the integration costs 35 ms on a hit and 237 ms on a
rebuild for nix-direnv. For flake-env it costs 8 ms and 8 ms. The 92 ms
`cold-nocache` row is the honest cost of an environment this machine has never
evaluated: 65 ms of nix evaluation and 27 ms of everything else, direnv and the
shell included.

The `edit` row appends a comment to `flake.nix` before every run. nix-direnv
re-evaluates and rebuilds, 2.18 s; flake-env hashes the parsed tokens, finds the
same cache entry, and restores in 26 ms.

Hyperfine also reports CPU time, which shows that the gap is computed work rather than waiting: 32 ms for a flake-env hit against 64 ms for nix-direnv, and 33 against 210 ms on the cold case. CPU time can exceed wall time here because direnv's Go runtime runs several threads, so read it as a relative signal. `METRICS=all` adds hardware counters, which are Linux-only.

The tables in `target/bench/results/*.md` are the raw export.

## aarch64 macOS

Measured on an Apple Silicon Mac (macOS 27.3, direnv 2.38.2, Determinate Nix
3.24.5 with Nix 2.35.6, hyperfine 2.0.0). Same harness, same vendored
nix-direnv 3.2.0, same dev shell.

| case | nix-direnv | flake-env |
| --- | ---: | ---: |
| `hit` (cache hit) | 283.2 ± 18.5 ms | 149.8 ± 8.8 ms |
| `cold` (`.direnv` deleted) | 1.091 ± 0.029 s | 0.131 ± 0.014 s |
| `cold-nocache` (same, shared cache off) | 1.113 ± 0.043 s | 0.353 ± 0.016 s |
| `floor` (direnv alone) | 105.2 ± 6.2 ms | 104.9 ± 5.9 ms |
| `eval-warm` (`nix print-dev-env`) | 212.3 ± 6.4 ms | — |
| `eval-cold` (source changed) | 474.9 ± 27.7 ms | — |

The floor is 105 ms here, against 18 ms on Linux: direnv's process startup
dominates on this host. Subtract it to compare the work each integration adds.
nix-direnv adds 178 ms to a hit and 986 ms to a cold load. flake-env adds 45 ms
and 26 ms. The cold-nocache row is the honest first evaluation on this machine:
248 ms above the floor, against 1.0 s for nix-direnv.

## Standalone

Measured from a plain shell, without the dev shell's overhead on each row.

| scenario | flake-env |
| --- | ---: |
| warm hit | 22 ms |
| `.direnv` deleted, same project path | 22 ms |
| `.direnv` deleted, new project path | 37 ms |
| `.direnv` deleted, shared cache disabled | 87 ms |
| `flake.nix` edited, devShell changes | 381 ms |
| comment or layout edit only | ~1 ms |

The new-project case pays ~15 ms more because the gcroot for that path does
not exist yet and must be registered through the daemon.

## Comment edits (2026-12-12)

The cache key now hashes the parsed tokens of each `.nix` file and records the
files the evaluation imported. An edit that changes only comments or layout no
longer invalidates the environment.

| scenario | flake-env |
| --- | ---: |
| cache hit, 3 `.nix` files | 0.76 ms |
| cache hit, 500 unrelated `.nix` files | 0.79 ms |
| comment in `flake.nix` | 1.7 ms |
| comment in an imported `devshell.nix` | 1.5 ms |
| comment plus a deleted `.direnv` | 1.3 ms |
| add `pkgs.curl` to the devShell | 634 ms |
| remove it again (state seen before) | 66 ms |

Through direnv on the bench fixture, a comment edit is 26 ms for flake-env
against 2.13 s for nix-direnv 3.2.0. nix-direnv re-evaluates and rebuilds the
profile; flake-env restores the cached script. A devShell change still pays the
evaluation and the `get-env.sh` build.

## What changed against upstream

- Version checks, the profile hash, the mtime scan, the reload helper and the
  scratch directory are computed in process.
- One daemon connection registers every gcroot through `AddIndirectRoot`
  instead of one `nix build --out-link` process per root. It is opened before
  the evaluation, so its ~14 ms setup overlaps with it, and it is skipped
  entirely when Nix's auto-root entry for the link already exists.
- Input store paths are computed from `flake.lock` and the lock's NAR hash.
  `nix flake archive` is only called when a path is missing from the store.
- The watch list is re-encoded in the format the calling shell reads, in
  process. That is direnv's blob or the plain list of an older zirenv. No
  `direnv` binary is needed for it.
- The environment is cached under `$XDG_CACHE_HOME/flake-env` and keyed on the
  fixed files and the files the evaluation imported, so a fresh checkout of the
  same flake reuses it. `.nix` files are hashed by their parsed tokens, so
  comments and layout do not invalidate. The project directory is stored as a
  placeholder inside the cached environment and restored per checkout. Entries
  older than 30 days are dropped when a new one is written.

## Limits

- `nix print-dev-env` is the evaluator and stays a process. A cache hit costs
  64 ms, and a semantic source change costs ~360 ms because Nix's eval cache is
  keyed on the flake's source hash. A comment or layout edit is served from the
  shared cache and does not run nix.
- A flake revision that is not in the store still needs `nix flake archive`,
  because evaluation does not materialise the input tree.
- `--offline` does not help that call: the cost is local ingest, not network.
- The key follows the `.nix` files Nix parsed during evaluation. A
  `builtins.readFile` of JSON, TOML or another data file is not tracked, and a
  flake that uses `self`, source positions or fetchers falls back to hashing
  bytes, so comment edits re-evaluate it.
