# opencode-proxy

One OpenCode service endpoint that fans out to a sandboxed backend per workspace.

## The problem

OpenCode's server can host several workspaces, but a sandbox fixes the process's cwd, so one sandboxed process cannot cover several workspaces. Running a server per workspace yourself means several registrations competing for clients (the CLI's service bootstrap can spawn a bare `serve --service`), one server holding the automation leader lease and running every workspace's automations in its own sandbox, no single endpoint the mobile app can pair with, and sandboxes wired by hand. Running one shared server keeps the endpoint, but gives up a separate sandbox per workspace.

## The solution

The proxy owns the OpenCode service registration and starts one sandboxed backend per requested workspace directory. Clients attach to that one endpoint: the proxy routes each request by directory to the backend whose sandbox covers it, resolves existing sessions from OpenCode's database, and merges every backend's event stream into one client connection. The sandbox runner is configurable, so nono is an example rather than a requirement.

## Features

- One OpenCode service endpoint for every paired client, including the mobile app.
- One sandboxed backend per requested workspace directory.
- One pairing works across backends: they share the same OpenCode password.
- The proxy owns the registration and stops a leftover `serve --service` at startup.
- Schedule-based automations fire in the backend whose sandbox covers each workspace.

## Comparison

How the common alternatives compare:

| | Default (single service) | Separate sandboxed instances (recommended nono) | opencode-proxy |
| --- | --- | --- | --- |
| Server processes | one server for all workspaces | one standalone client per workspace, started manually | one server per requested directory; default at boot, rest on demand |
| Service registration / API | ⚠️ yes, one, but a stray `serve --service` can overwrite it | ❌ none, so no service API | ✅ yes, owned by the proxy |
| Mobile app / single endpoint | ✅ yes, all workspaces share that one server | ❌ no endpoint to pair with | ✅ configured workspaces reachable by session ID through one endpoint |
| Isolation / sandboxing | ❌ none; all workspaces share one server process | ✅ per instance via sandbox, but no service API | ✅ a per-workspace service with configurable sandbox |
| Event streams | ✅ one stream for that server | ❌ no service stream; each client sees only its own session | ✅ all backends merged into one connection |

✅ supported, ❌ not available, ⚠️ with caveats.

## How it works

On startup the proxy takes over OpenCode's local service registration (`~/.local/state/opencode/service.json`) with its own address, pid, version, and password, and rewrites it if another process replaces it. OpenCode clients therefore discover and attach to the proxy like any other service: a session started while the proxy is running is served by the backend whose workspace matches it, instead of a private server process. Requests are routed by the session's workspace, which the proxy resolves from OpenCode's database, so one endpoint covers every workspace.

`opencode pair` keeps working because it resolves the same registration; pairing and code redemption are forwarded to the default backend. `GET /api/info` reports the proxy's own pid and version, so clients see a normal service and do not spawn a replacement `serve --service`. A stale registration from such a service is stopped before the proxy takes over.

The proxy itself runs outside the sandbox: it only needs OpenCode's SQLite database and the shared service password, while each backend is sandboxed. Treat its host account as part of the trust boundary.

## Setup

Build the binary with `nix build .#opencode-proxy` (or `nix develop --command cargo build --release` and use `target/release/opencode-proxy`), then configure it through environment variables: `HOME`, `OPENCODE_PROXY_HOST`, `OPENCODE_PROXY_OPENCODE`, and `OPENCODE_PROXY_ALLOW` (newline-separated directories) are required; `OPENCODE_PROXY_SANDBOX` and `OPENCODE_PROXY_SANDBOX_INIT` take a command prefix as a JSON array or whitespace-separated words, with the CLI and its `serve` arguments appended to the former. Optional variables are `OPENCODE_PROXY_PORT`, `OPENCODE_PROXY_DEFAULT_DIR`, `OPENCODE_PROXY_CONFIG`, `XDG_STATE_HOME`, and `XDG_DATA_HOME`. The same values can come from the optional settings file below; environment variables take precedence.

Put the non-secret settings in a JSON file, for example `~/.config/opencode-proxy/settings.json`:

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

### Nix

The repository flake exposes the `opencode-proxy` package, a NixOS module, and a home-manager module.

#### NixOS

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

#### home-manager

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
