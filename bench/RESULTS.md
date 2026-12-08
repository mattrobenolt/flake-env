# Results

Measured with `just bench` on the NixOS host (aarch64, Nix 2.36.0, direnv
2.38.2, hyperfine 2.0.0). Both implementations are commands in the same
hyperfine run per case, so the comparison and its spread come from hyperfine.
flake-env is the release build; the debug build is about 1 ms slower per row.
`bench/impl/nix-direnv` is upstream 3.2.0, unmodified. Run from inside the dev
shell, so every row includes the same direnv overhead.

## Harness

Means ± σ from hyperfine's own markdown export. Each case is one hyperfine run
with the two implementations as commands, so the spread and the relative
comparison are hyperfine's. nix-direnv is measured first because hyperfine
compares against the first command, so its change column reads as flake-env
being faster.

| case | nix-direnv | flake-env |
| --- | ---: | ---: |
| `hit` (cache hit) | 49.9 ± 0.6 ms | 24.5 ± 0.3 ms |
| `cold` (`.direnv` deleted) | 257.4 ± 0.5 ms | 25.6 ± 0.7 ms |
| `cold-nocache` (same, shared cache off) | 259.2 ± 0.2 ms | 92.0 ± 1.5 ms |
| `floor` (direnv alone) | 18.2 ± 0.5 ms | 17.7 ± 0.6 ms |
| `eval-warm` (`nix print-dev-env`) | 63.6 ± 0.7 ms | — |
| `eval-cold` (source changed) | 358.6 ± 9.1 ms | — |

The eval cases run a single command, since both implementations call the same
`nix print-dev-env`.

The floor row is the control for ordering bias: 0.5 ms apart, so a row is
comparable across implementations.

Above its own floor, the integration costs 32 ms on a hit and 239 ms on a
rebuild for nix-direnv. For flake-env it costs 7 ms and 8 ms. The 92 ms
`cold-nocache` row is the honest cost of an environment this machine has never
evaluated: 64 ms of nix evaluation and 28 ms of everything else, direnv and the
shell included.

Hyperfine also reports CPU time, which shows that the gap is computed work rather than waiting: 32 ms for a flake-env hit against 64 ms for nix-direnv, and 33 against 210 ms on the cold case. CPU time can exceed wall time here because direnv's Go runtime runs several threads, so read it as a relative signal. `METRICS=all` adds hardware counters, which are Linux-only.

The tables in `target/bench/results/*.md` are the raw export.

## Standalone

Measured from a plain shell, without the dev shell's overhead on each row.

| scenario | flake-env |
| --- | ---: |
| warm hit | 22 ms |
| `.direnv` deleted, same project path | 22 ms |
| `.direnv` deleted, new project path | 37 ms |
| `.direnv` deleted, shared cache disabled | 87 ms |
| `flake.nix` edited | 381 ms |

The new-project case pays ~15 ms more because the gcroot for that path does
not exist yet and must be registered through the daemon.

## What changed against upstream

- Version checks, the profile hash, the mtime scan, the reload helper and the
  scratch directory are computed in process.
- One daemon connection registers every gcroot through `AddIndirectRoot`
  instead of one `nix build --out-link` process per root. It is opened before
  the evaluation, so its ~14 ms setup overlaps with it, and it is skipped
  entirely when Nix's auto-root entry for the link already exists.
- Input store paths are computed from `flake.lock` and the lock's NAR hash.
  `nix flake archive` is only called when a path is missing from the store.
- The direnv watch list is re-encoded in process instead of calling
  `direnv watch`.
- The environment is cached under `$XDG_CACHE_HOME/flake-env` and keyed on the
  contents of the files that decide staleness, so a fresh checkout of the same
  flake reuses it. The project directory is stored as a placeholder inside the
  cached environment and restored per checkout. Entries older than 30 days are
  dropped when a new one is written.

## Limits

- `nix print-dev-env` is the evaluator and stays a process. A cache hit costs
  64 ms, and a source change costs ~360 ms because Nix's eval cache is keyed on
  the flake's source hash.
- A flake revision that is not in the store still needs `nix flake archive`,
  because evaluation does not materialise the input tree.
- `--offline` does not help that call: the cost is local ingest, not network.
- The shared cache repeats the staleness rule the mtime check already uses. A
  file that the flake imports but that is not watched is invisible to both.
