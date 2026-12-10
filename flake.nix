{
  description = "One OpenCode service endpoint that fans out to a sandboxed backend per workspace";

  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs?ref=nixos-unstable";
  };

  outputs = inputs:
    let
      module = { lib, pkgs, config, ... }:
        import ./module.nix {
          self = inputs.self;
          inherit lib pkgs config;
        };

      hmModule = { lib, pkgs, config, ... }:
        import ./module.nix {
          self = inputs.self;
          inherit lib pkgs config;
          homeManager = true;
        };
    in
    {
      packages = builtins.mapAttrs (
        system: pkgs: {
          opencode-proxy = pkgs.callPackage ./package.nix { };
          default = inputs.self.packages.${system}.opencode-proxy;
        }
      ) inputs.nixpkgs.legacyPackages;

      devShells = builtins.mapAttrs (system: pkgs: {
        default = pkgs.mkShell {
          packages = with pkgs; [
            cargo
            clippy
            rustc
            rustfmt
            rust-analyzer
            git
          ];
        };
      }) inputs.nixpkgs.legacyPackages;

      nixosModules = {
        default = module;
        opencode-proxy = module;
      };

      homeManagerModules = {
        default = hmModule;
        opencode-proxy = hmModule;
      };
    };
}
