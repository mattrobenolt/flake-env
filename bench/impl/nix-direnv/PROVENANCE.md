# Baseline implementation

`direnvrc` is an unmodified copy of nix-direnv 3.2.0.

- Source: https://raw.githubusercontent.com/nix-community/nix-direnv/3.2.0/direnvrc
- Upstream: https://github.com/nix-community/nix-direnv
- Version: 3.2.0 (tag), the release that predates the removal of
  `_nix_refresh_gcroots` on `master`
- License: MIT (see the upstream repository)
- md5: 42ae32dee9a060bc9c0dbd521b2ce4f2

The upstream file is used rather than a nixpkgs build of it: nixpkgs resholve
substitutes absolute store paths for `basename`, `sort`, `touch`, `rm` and
`sha1sum`, which makes the file host-specific.

Vendored so that a benchmark run does not change when the local nix-direnv
package changes. To compare a different revision, add it as a new directory
under `bench/impl/`; `bench/run.sh` measures every implementation it finds.
