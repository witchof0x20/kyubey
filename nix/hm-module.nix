self:
{ config, lib, pkgs, ... }:
let
  cfg = config.programs.kyubey;
  toml = pkgs.formats.toml { };
in
{
  options.programs.kyubey = {
    enable = lib.mkEnableOption "kyubey, which plans where Nix builds and transfers happen";

    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      defaultText = lib.literalExpression "kyubey.packages.\${system}.default";
      description = "The kyubey package to install.";
    };

    hostsFile = lib.mkOption {
      # A string, not a path: a path literal would copy your network layout
      # into the world-readable Nix store.
      type = lib.types.nullOr (lib.types.strMatching "/.*");
      default = null;
      example = "/home/alice/nixos/.kyubey-hosts.toml";
      description = ''
        Absolute path of the hosts file, as a string. It is read at run time
        and should not be committed. When null, kyubey uses the file that
        `kyubey init` created.
      '';
    };

    settings = lib.mkOption {
      type = lib.types.submodule {
        options = {
          ask_upload_mb = lib.mkOption {
            type = lib.types.ints.unsigned;
            default = 200;
            description = "Ask before uploading more than this many megabytes.";
          };
          close_margin = lib.mkOption {
            type = lib.types.numbers.between 0 10;
            default = 0.2;
            description = "Ask when the second-best plan is within this fraction of the best.";
          };
          battery_penalty = lib.mkOption {
            type = lib.types.numbers.between 1 1000;
            default = 3.0;
            description = "How many times worse a local build counts while on battery.";
          };
          reconnect_minutes = lib.mkOption {
            type = lib.types.ints.between 0 1440;
            default = 5;
            description = "How long to keep trying to reconnect to a host before going on without it.";
          };
          hydra = lib.mkOption {
            type = lib.types.bool;
            default = false;
            description = ''
              Look up build times on hydra.nixos.org for packages that none of
              your machines have built. This tells Hydra their names. Only names
              that exist in Nixpkgs are sent.
            '';
          };
        };
      };
      default = { };
      description = "Preferences written to {file}`$XDG_CONFIG_HOME/kyubey/config.toml`.";
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [{
      assertion = cfg.hostsFile == null || !lib.hasPrefix builtins.storeDir cfg.hostsFile;
      message = "programs.kyubey.hostsFile must not be in the Nix store: it describes your network.";
    }];
    home.packages = [ cfg.package ];
    xdg.configFile."kyubey/config.toml".source = toml.generate "kyubey-config.toml"
      (cfg.settings // lib.optionalAttrs (cfg.hostsFile != null) { hosts_file = cfg.hostsFile; });
  };
}
