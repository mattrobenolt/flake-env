# flake-env

A cached flake devShell for direnv and zirenv, without the shell script.

`use flake` in an `.envrc` needs to turn a flake into an environment. The
existing integration writes a bash script from `nix print-dev-env` and re-runs
a pile of helpers on every load. flake-env does the same job in one binary and
removes the process spawns:

| case | nix-direnv | flake-env |
| --- | ---: | ---: |
| cache hit | 49.9 ms | 24.5 ms |
| `.direnv` deleted | 257.4 ms | 25.6 ms |
| never evaluated here | 259.2 ms | 92.0 ms |
| direnv alone | 18.2 ms | 17.7 ms |

Measured on aarch64 Linux with `just bench`; see [bench/RESULTS.md](bench/RESULTS.md).
The remaining cost is `nix print-dev-env` itself.

## What it does

`use flake` becomes a thin shim that evaluates the binary's output. The binary:

- checks the cached environment against the files that decide staleness;
- evaluates the flake with `nix print-dev-env` when the cache is cold;
- registers the environment and its inputs as garbage-collection roots over
  the nix daemon socket, in one connection;
- computes input store paths from `flake.lock`, so `nix flake archive` is only
  called when an input is missing from the store;
- re-encodes the watch list in the format the calling shell reads: direnv's
  base64(zlib(JSON)) blob, or the plain path list of a zirenv that predates
  the blob. No `direnv` binary is needed on the PATH;
- caches the environment outside the project, keyed on the contents of the
  files it reads, so a fresh checkout or a deleted `.direnv` costs nothing.

The exported environment is byte-identical to nix-direnv's for the same flake.

## Install

The package installs the shim at `$out/share/flake-env/direnvrc`. Point the
direnv config directory at it; the shell sources every `lib/*.sh`:

```sh
ln -s "$(nix build --no-link --print-out-paths .#default)/share/flake-env/direnvrc" \
  ~/.config/direnv/lib/flake-env.sh
```

Under home-manager, use the same path as the source of
`xdg.configFile."direnv/lib/flake-env.sh"`. That replaces
`programs.direnv.nix-direnv.enable`. The repository does not ship a
home-manager module yet.

## Command line

```
usage: flake-env [FLAKE [NIX-ARGS]...]

options:
  -h, --help     print the help and exit
  -V, --version  print the version and exit
```

`FLAKE` defaults to `.`. Extra arguments pass through to
`nix print-dev-env`. `--help` and `--version` never read the current
directory.

## Status

Flake-only. `use nix` (shell.nix) is not implemented, and neither is the
home-manager module that would replace `programs.direnv.nix-direnv`. Both are
next.

## Development

`just` recipes assume the dev shell:

```sh
just ci      # fmt, clippy, tests, shellcheck
just bench   # build release, benchmark against the nix-direnv baseline
just build   # debug build
```

`bench/` holds the harness, a fixture flake, and the vendored nix-direnv
baseline it compares against.
