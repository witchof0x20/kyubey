# Evaluates the module against stubs of the home-manager options it sets, and
# has kyubey itself accept the file it generates.
{ self, pkgs }:
let
  inherit (pkgs) lib;
  kyubey = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
  stubs = {
    options = {
      assertions = lib.mkOption { type = lib.types.listOf lib.types.attrs; };
      home.packages = lib.mkOption { type = lib.types.listOf lib.types.package; };
      xdg.configFile = lib.mkOption { type = lib.types.attrsOf lib.types.attrs; };
    };
    config._module.args = { inherit pkgs; };
  };
  eval = kyubeyCfg: (lib.evalModules {
    modules = [ stubs self.homeManagerModules.default { programs.kyubey = { enable = true; } // kyubeyCfg; } ];
  }).config;
  file = c: c.xdg.configFile."kyubey/config.toml".source;
  ok = c: lib.all (a: a.assertion) c.assertions;
  custom = eval { hostsFile = "/home/alice/.kyubey-hosts.toml"; settings.ask_upload_mb = 50; };
in
assert ok (eval { });
assert ok custom;
assert !(ok (eval { hostsFile = "${builtins.storeDir}/x"; }));
assert !(builtins.tryEval (file (eval { hostsFile = ./hm-module.nix; })).drvPath).success;
pkgs.runCommand "kyubey-hm-module-check" { nativeBuildInputs = [ kyubey ]; } ''
  export HOME=$TMPDIR XDG_CONFIG_HOME=$TMPDIR/c
  mkdir -p $XDG_CONFIG_HOME/kyubey
  cp ${file (eval { })} $XDG_CONFIG_HOME/kyubey/config.toml
  kyubey config
  cp -f ${file custom} $XDG_CONFIG_HOME/kyubey/config.toml
  kyubey config | tee out
  grep -qx 'ask_upload_mb = 50' out
  grep -qx 'hosts_file = "/home/alice/.kyubey-hosts.toml"' out
  touch $out
''
