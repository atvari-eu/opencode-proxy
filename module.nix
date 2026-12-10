{ self, lib, pkgs, config, homeManager ? false, ... }:

let
  cfg = config.services.opencode-proxy;

  environment = {
    OPENCODE_PROXY_PORT = toString cfg.port;
    OPENCODE_PROXY_OPENCODE = cfg.opencode;
    OPENCODE_PROXY_ALLOW = lib.concatStringsSep "\n" cfg.workspaces;
    SQLITE_TMPDIR = "/tmp";
  }
  // lib.optionalAttrs (cfg.hostCommand == null) {
    OPENCODE_PROXY_HOST = cfg.host;
  }
  // lib.optionalAttrs (cfg.defaultWorkspace != null) {
    OPENCODE_PROXY_DEFAULT_DIR = cfg.defaultWorkspace;
  }
  // lib.optionalAttrs (cfg.sandbox != [ ]) {
    OPENCODE_PROXY_SANDBOX = builtins.toJSON cfg.sandbox;
  }
  // lib.optionalAttrs (cfg.sandboxInit != [ ]) {
    OPENCODE_PROXY_SANDBOX_INIT = builtins.toJSON cfg.sandboxInit;
  }
  // cfg.environment;

  exports = lib.concatStringsSep "\n" (
    lib.mapAttrsToList (name: value: "export ${name}=${lib.escapeShellArg (toString value)}")
      environment
  );

  hostExport = lib.optionalString (cfg.hostCommand != null) ''
    export OPENCODE_PROXY_HOST="$(${cfg.hostCommand})"
  '';

  serviceConfig = {
    Type = "simple";
    ExecStart = pkgs.writeShellScript "opencode-proxy" ''
      set -eu
      ${exports}
      ${hostExport}
      exec ${lib.getExe cfg.package}
    '';
    Restart = "on-failure";
    RestartSec = 5;
  } // lib.optionalAttrs (!cfg.userService && !homeManager) {
    User = cfg.user;
  };

  # home-manager's user units use Unit/Service/Install; NixOS uses the flat
  # description/serviceConfig/wantedBy shape.
  service = if homeManager then {
    Unit.Description = "OpenCode workspace proxy";
    Service = serviceConfig;
    Install.WantedBy = [ "default.target" ];
  } else {
    description = "OpenCode workspace proxy";
    inherit serviceConfig;
  };
in
{
  options.services.opencode-proxy = {
    enable = lib.mkEnableOption "the OpenCode workspace proxy";

    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.system}.opencode-proxy;
      defaultText = lib.literalExpression "opencode-proxy.packages.<system>.opencode-proxy";
      description = "The opencode-proxy package to run.";
    };

    userService = lib.mkOption {
      type = lib.types.bool;
      default = homeManager;
      description = ''
        Run as a systemd user service instead of a system service. The
        home-manager module always does this. Clients that check the user
        manager (systemctl --user) need a user service; enable lingering if
        the proxy must start at boot.
      '';
    };

    user = lib.mkOption {
      type = lib.types.str;
      default = "root";
      description = "User to run a system service as. Ignored for user services.";
    };

    host = lib.mkOption {
      type = lib.types.str;
      default = "127.0.0.1";
      description = ''
        Address to bind and advertise in the OpenCode service registration.
        Set a reachable address (such as a tailnet IP) for remote clients.
        Ignored when hostCommand is set.
      '';
    };

    hostCommand = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = ''
        Shell command whose stdout is the bind address, evaluated at service
        start. Useful when the address is dynamic. The service fails and is
        restarted until the command succeeds.
      '';
      example = "tailscale ip -4";
    };

    port = lib.mkOption {
      type = lib.types.port;
      default = 49374;
      description = "Port for the proxy's service endpoint.";
    };

    opencode = lib.mkOption {
      type = lib.types.str;
      default = "opencode";
      description = ''
        OpenCode CLI launched for each backend. Give an absolute store path if
        it is not on the service's PATH.
      '';
    };

    workspaces = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [
        "/etc/nixos"
        "/home/felschr/dev"
      ];
      description = ''
        Directories a backend may be started for. Each gets its own backend;
        missing directories are skipped at startup.
      '';
    };

    defaultWorkspace = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = "Workspace used for unscoped requests. Defaults to the first existing workspace.";
    };

    sandbox = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [
        "/path/to/nono"
        "run"
        "--allow-cwd"
        "--allow-file"
        "/dev/ptmx"
        "--profile"
        "nolabs-ai/opencode"
        "--"
      ];
      description = ''
        Command prefix that starts each backend. The OpenCode CLI and its serve
        arguments are appended, so include a trailing "--" when the runner
        needs one. Empty runs the CLI without a sandbox.
      '';
    };

    sandboxInit = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [
        "/path/to/nono"
        "pull"
        "nolabs-ai/opencode"
        "--silent"
      ];
      description = "Optional command run once at startup before any backend starts.";
    };

    environment = lib.mkOption {
      type = lib.types.attrsOf lib.types.str;
      default = { };
      description = "Additional environment variables for the proxy process.";
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = cfg.workspaces != [ ];
        message = "services.opencode-proxy.workspaces must list at least one directory";
      }
      {
        assertion = !homeManager || cfg.userService;
        message = "services.opencode-proxy.userService must be true in the home-manager module";
      }
    ];

    systemd = {
      user.services.opencode-proxy = lib.mkIf cfg.userService (
        service // lib.optionalAttrs (!homeManager) { wantedBy = [ "default.target" ]; }
      );
    } // lib.optionalAttrs (!homeManager) {
      services.opencode-proxy = lib.mkIf (!cfg.userService) (
        service
        // {
          wantedBy = [ "multi-user.target" ];
          after = [ "network-online.target" ];
          wants = [ "network-online.target" ];
        }
      );
    };
  };
}
