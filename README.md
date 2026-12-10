# opencode-proxy

One OpenCode service endpoint that fans out to a sandboxed backend per workspace.

The proxy owns the OpenCode service registration and starts one backend per allowed workspace. It routes requests by directory, resolves existing sessions from OpenCode's database, and merges every backend's event stream into one client connection. The sandbox runner is configurable, so nono is an example rather than a requirement.

## Nix

### NixOS

```nix
{
  inputs.opencode-proxy.url = "github:atvari-eu/opencode-proxy";

  outputs = { nixpkgs, opencode-proxy, ... }: {
    nixosConfigurations.myhost = nixpkgs.lib.nixosSystem {
      system = "x86_64-linux";
      modules = [
        opencode-proxy.nixosModules.default
        {
          services.opencode-proxy = {
            enable = true;
            user = "myuser";
            userService = true;
            hostCommand = "tailscale ip -4";
            opencode = "/path/to/opencode";
            workspaces = [ "/home/myuser/dev" ];
            sandbox = [
              "/path/to/nono"
              "run"
              "--allow-cwd"
              "--allow-file"
              "/dev/ptmx"
              "--profile"
              "nolabs-ai/opencode"
              "--"
            ];
            sandboxInit = [
              "/path/to/nono"
              "pull"
              "nolabs-ai/opencode"
              "--silent"
            ];
          };
        }
      ];
    };
  };
}
```

`nix build .#opencode-proxy` produces the binary, and `nix develop` provides a Rust toolchain.

The binary is configured through environment variables: `HOME`, `OPENCODE_PROXY_HOST`, `OPENCODE_PROXY_OPENCODE`, and `OPENCODE_PROXY_ALLOW` (newline-separated directories) are required; `OPENCODE_PROXY_SANDBOX` and `OPENCODE_PROXY_SANDBOX_INIT` take a command prefix as a JSON array or whitespace-separated words, with the CLI and its `serve` arguments appended to the former. Optional variables are `OPENCODE_PROXY_PORT`, `OPENCODE_PROXY_DEFAULT_DIR`, `OPENCODE_PROXY_CONFIG`, `XDG_STATE_HOME`, and `XDG_DATA_HOME`. The same values can come from the optional settings file below; environment variables take precedence.

### home-manager

The home-manager module takes the same options and always runs the proxy as a systemd user service named `opencode-proxy`. `user` and `userService` are irrelevant there. Use it when the client checks `systemctl --user` for the service.

```nix
# in a home-manager configuration
{ inputs, ... }:
{
  imports = [ inputs.opencode-proxy.homeManagerModules.default ];

  services.opencode-proxy = {
    enable = true;
    hostCommand = "tailscale ip -4";
    opencode = "/path/to/opencode";
    workspaces = [ "/home/myuser/dev" ];
    sandbox = [
      "/path/to/nono"
      "run"
      "--allow-cwd"
      "--allow-file"
      "/dev/ptmx"
      "--profile"
      "nolabs-ai/opencode"
      "--"
    ];
  };
}
```

### Without Nix or home-manager

Build the binary with `nix build .#opencode-proxy` (or `nix develop --command cargo build --release` and use `target/release/opencode-proxy`), then put the non-secret settings in a JSON file, for example `~/.config/opencode-proxy/settings.json`:

```json
{
  "host": "100.64.0.1",
  "port": 49374,
  "opencode": "/absolute/path/to/opencode",
  "workspaces": [ "/home/me/dev" ],
  "defaultWorkspace": "/home/me/dev",
  "sandbox": [
    "/path/to/nono",
    "run",
    "--allow-cwd",
    "--allow-file",
    "/dev/ptmx",
    "--profile",
    "nolabs-ai/opencode",
    "--"
  ],
  "sandboxInit": [
    "/path/to/nono",
    "pull",
    "nolabs-ai/opencode",
    "--silent"
  ],
  "configFile": "/home/me/.config/opencode/service.json"
}
```

```console
$ OPENCODE_PROXY_SETTINGS=~/.config/opencode-proxy/settings.json opencode-proxy
```

The file keys are `host`, `port`, `opencode`, `workspaces`, `defaultWorkspace`,
`sandbox`, `sandboxInit`, and `configFile`; the two prefix keys also accept a
single string in the same form as their environment variables. Environment variables override the
file, so per-run values and secrets can stay in the environment, for example
`OPENCODE_PROXY_HOST=... opencode-proxy`. The service password is never kept in
the settings file: it is generated in `configFile` (default
`~/.config/opencode/service.json`), which you can place on an encrypted or
otherwise protected path.

A plain systemd user unit only needs the settings file path:

```ini
[Service]
Environment=OPENCODE_PROXY_SETTINGS=%h/.config/opencode-proxy/settings.json
ExecStart=/path/to/opencode-proxy
Restart=on-failure
RestartSec=5
```

## License

[MIT](LICENSE) © [atvari GmbH](https://atvari.eu)

---

<a href="https://atvari.eu/">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://atvari.eu/images/logo-white.svg">
    <source media="(prefers-color-scheme: light)" srcset="https://atvari.eu/images/logo.svg">
    <img src="https://atvari.eu/images/logo.svg" alt="atvari" width="180">
  </picture>
</a>

**Need help with Rust, Nix, or Cloud?**
[atvari](https://atvari.eu/) offers consulting and contracting for
Rust, Nix/NixOS, and cloud engineering. [Get in touch.](https://atvari.eu/contact/)
