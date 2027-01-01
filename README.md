# kyubey

Works out where Nix should build, download and transfer across machines with
different architectures, links, power and trust. Currently it only plans: it
never builds, copies or activates anything.

```
kyubey init [DIR]            create .kyubey-hosts.toml and gitignore it
kyubey scan                  measure links between hosts, and our speed to them;
                             saved once per Wi-Fi name or wired gateway
kyubey hosts                 load, idle cores, power, disk, link speed
kyubey trust [FLAKE]         choose which hosts may build for a project
kyubey plan build .#foo      options for a build
kyubey plan switch [HOST]    options for a system configuration
```

Times are rough guesses until kyubey records real builds.

## Where things live

| What | Where |
|---|---|
| Preferences | `~/.config/kyubey/config.toml`, from the home-manager module |
| Hosts | `.kyubey-hosts.toml`, gitignored; the template documents its fields |
| Trust, scans | `~/.local/share/kyubey/` |

Trust is kept outside the project so a cloned repository cannot grant itself
builders.

## home-manager

```nix
{
  imports = [ inputs.kyubey.homeManagerModules.default ];
  programs.kyubey = {
    enable = true;
    # A string, so the file is not copied into the Nix store.
    hostsFile = "/home/alice/nixos/.kyubey-hosts.toml";
    settings.ask_upload_mb = 200;
  };
}
```
