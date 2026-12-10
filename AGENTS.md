# AGENTS.md

## Commands

- Use `nix flake show`, `nix flake check`, and
  `nix build .#opencode-proxy --no-link` from the repo root.
- `nix build` runs all 14 Rust tests via `cargoCheckHook`; `nix flake check`
  only evaluates outputs. For one test:
  `CARGO_HOME=/tmp/opencode/cargo nix develop . --command cargo test <filter> -- --exact`.
  A writable `CARGO_HOME` is needed because the default `~/.cargo/registry`
  is not writable here.
- `nix build` writes a `result` symlink unless `--no-link` is used; it is
  gitignored.

## Layout and invariants

- `src/main.rs` is the whole proxy: routing, backend lifecycle, event fan-in,
  automations, and service registration. Read `DESIGN.md` before touching
  `route`, `spawn_backend`, `respond_events`, or the registration code.
- `flake.nix` maps the package and dev shell over
  `inputs.nixpkgs.legacyPackages`, and wraps `module.nix` in a lambda so NixOS
  applies `self`, `lib`, `pkgs`, and `config` at evaluation time. Importing
  `module.nix` with only `self` fails with "called without required arguments".
- `module.nix` generates a shell wrapper that exports all `OPENCODE_PROXY_*`
  variables; `hostCommand` is evaluated in that wrapper. `userService = true`
  installs `systemd.user.services.opencode-proxy` without `User=`, for clients
  that check `systemctl --user`. `homeManagerModules.default` reuses the same
  module with `homeManager = true`: it always installs a user unit, but
  home-manager's unit shape is `Unit`/`Service`/`Install`, not the NixOS
  `description`/`serviceConfig`/`wantedBy` shape.
- Config precedence is env > `OPENCODE_PROXY_SETTINGS` JSON file > defaults.
  File keys are `host`, `port`, `opencode`, `workspaces`, `defaultWorkspace`,
  `sandbox`, `sandboxInit`, `configFile`; the two prefix keys also accept a
  single string. Keep secrets out of the file: the
  service password lives in `configFile`, not in settings or CLI flags.
- No sandbox tool is hardcoded in Rust. `OPENCODE_PROXY_SANDBOX` and
  `OPENCODE_PROXY_SANDBOX_INIT` are command prefixes (JSON array or
  whitespace-separated words); the CLI and `serve` arguments are appended to
  the first, nothing to the second. Keep nono in examples only.
- `OPENCODE_PROXY_ALLOW` is newline-separated. Paths are canonicalized at
  startup, missing ones are skipped, and an empty list fails the module
  assertion and the binary. The default workspace is
  `OPENCODE_PROXY_DEFAULT_DIR` or the first allowed directory.
- The README's atvari footer is copied verbatim from other atvari repos and
  was requested explicitly. Keep it byte-for-byte unchanged.
