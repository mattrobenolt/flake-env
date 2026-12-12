# flake-env

`use flake` for direnv and [zirenv](https://github.com/mattrobenolt/zirenv),
without the shell script.

nix-direnv turns a flake into an environment with 600 lines of bash and a dozen
processes per load. flake-env does the same job in one binary. It caches the
script that `nix print-dev-env` prints, checks that cache against the files
that decide staleness, and returns the environment to the shell. The exported
environment is byte-identical to nix-direnv's.

## Numbers

Linux aarch64, direnv 2.38.2, means ± σ from `just bench`:

| case | nix-direnv 3.2.0 | flake-env |
| --- | ---: | ---: |
| cache hit | 49.9 ± 0.6 ms | 24.5 ± 0.3 ms |
| `.direnv` deleted | 257.4 ± 0.5 ms | 25.6 ± 0.7 ms |
| flake never evaluated here | 259.2 ± 0.2 ms | 92.0 ± 1.5 ms |
| direnv alone, no flake | 18.2 ± 0.5 ms | 17.7 ± 0.6 ms |

macOS arm64, one laptop run:

| case | nix-direnv | flake-env |
| --- | ---: | ---: |
| cache hit | 286 ms | 156 ms |
| `.direnv` deleted | 1106 ms | 135 ms |
| flake never evaluated here | 1066 ms | 394 ms |

The last row of each table is the cost of an environment that the machine has
never evaluated. About 64 ms of it is nix evaluation. `nix print-dev-env` stays
a process, and it sets that floor.

Under zirenv the same fixture activates in 9 ms, against 22 ms through direnv.
zirenv removes the process spawn and the JSON round trip from the outer layer;
flake-env removes the nix work. zirenv's built-in `use_flake` caches nothing, so
it runs `print-dev-env` on every activation and takes 95 ms here.

An edit that changes only comments or layout no longer costs an evaluation. The
shared cache key is built from each `.nix` file's parsed tokens, and the files
the evaluation imported are recorded from Nix's `-v` trace, so a comment in
`flake.nix` or in an imported file takes about 1 ms instead of a rebuild. A
flake that references `self`, source positions, or `readFile` falls back to
hashing bytes, because those can observe what a comment changed.

`just bench` builds both implementations, runs the harness, and writes the
tables to `target/bench/results/`. `bench/RESULTS.md` records a full run.

## How it works

### Hot path

The `.envrc` calls `use flake`, the shim evaluates the shell code that the
binary prints, and direnv applies the result. On a cache hit the binary:

- compares the mtime of `flake.nix`, `flake.lock`, `devshell.toml`, the
  `.envrc`, the direnvrc files and the files the evaluation imported against the
  cached environment;
- if a watched file is newer, validates the parsed contents of those files
  against the shared cache before trusting it;
- returns the cached environment, with the project path rewritten for this
  checkout;
- re-encodes the watch list that direnv reads.

No nix process runs. The binary calls no `direnv` binary either, so a
zirenv-only machine works.

### Cold path

On a miss the binary runs `nix print-dev-env -v --profile`, stores the script,
records the files Nix parsed in a `.watch` sidecar, and registers the
environment and its inputs as garbage-collection roots through the nix daemon
socket. One connection carries every root (`AddIndirectRoot`). nix-direnv
spends one `nix build --out-link` process per root.

`flake.lock` carries the NAR hash of each input, so the binary computes the
store path of each input itself. `nix flake archive` runs only when an input is
missing from the store.

### Shared cache

The environment is also cached outside the project, in
`$XDG_CACHE_HOME/flake-env`, keyed on the fixed files and the files the
evaluation imported. A new checkout, or a deleted `.direnv`, restores from that
cache with no nix work: the fixed files find the entry, and the entry's watch
list is re-hashed to prove the answer still holds. The
project path appears in the cached environment (`out`, `NIX_LDFLAGS`), so the
cache holds a placeholder and restores the current path. Entries older than 30
days are removed as new ones are written. `FLAKE_ENV_NO_CACHE=1` skips the
cache.

## Install

Nix with flakes, and direnv or
[zirenv](https://github.com/mattrobenolt/zirenv):

```sh
nix profile add github:mattrobenolt/flake-env
ln -s ~/.nix-profile/share/flake-env/direnvrc ~/.config/direnv/lib/flake-env.sh
```

The shim calls the binary at its store path, so it needs no PATH entry. direnv
and zirenv both load every `.sh` file in `direnv/lib`, and this file replaces
their built-in `use flake`. Projects then work as they always did:

```sh
cd my-project
echo 'use flake' > .envrc
direnv allow
```

Under home-manager, add the flake as an input and set:

```nix
programs.direnv.enable = true;
programs.direnv.nix-direnv.enable = false;
xdg.configFile."direnv/lib/flake-env.sh".source =
  "${inputs.flake-env.packages.${pkgs.stdenv.hostPlatform.system}.default}/share/flake-env/direnvrc";
```

The repository does not ship a home-manager module yet.

## Command line

```
usage: flake-env [FLAKE [NIX-ARGS]...]

Evaluate FLAKE (default `.`) and print the shell code that direnv or zirenv
evals to activate its devShell. Extra arguments are passed to
`nix print-dev-env`.

options:
  -h, --help     print this help and exit
  -V, --version  print the version and exit
```

`--help` and `--version` never read the current directory, so they work where
there is no flake.

`--version` prints the flake revision the binary was built from, for example
`flake-env e9d5902`. A flake input pins a revision, so a tag would name the same
thing twice. A build from a dirty tree prints `dirty`.

## What is not there

- `use nix` (`shell.nix`). Flakes only.
- A home-manager module.
- Shells other than bash. The shim is a bash function, and direnv calls it from
  the `.envrc`, so the limit is the same as nix-direnv's.
- A cache key that follows every input. The key follows the `.nix` files
  Nix parsed during evaluation, recorded from its `-v` trace, plus the fixed
  files. A `builtins.readFile` of JSON, TOML or another data file is not
  tracked. A flake that uses `self`, `__curPos`, `unsafeGetAttrPos`, `readFile`,
  `readDir`, fetchers or `./.` falls back to hashing bytes, so a comment edit
  still re-evaluates it.

## Development

`just` recipes assume the dev shell:

```sh
just ci      # fmt, clippy, tests, shellcheck
just bench   # build release, benchmark against the nix-direnv baseline
just build   # debug build
```

`bench/` holds the harness, a fixture flake, and the vendored nix-direnv
baseline.

`FLAKE_ENV_DEBUG=1` prints daemon and cache diagnostics to stderr.
`FLAKE_ENV_TIMING=1` prints phase timings. `FLAKE_ENV_NO_CACHE=1` skips the
shared cache.

## License

MIT. `bench/impl/nix-direnv/direnvrc` is nix-direnv 3.2.0, also MIT, vendored as
the benchmark baseline.
