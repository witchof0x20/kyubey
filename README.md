# kyubey

Works out where Nix should build, download and transfer across machines with
different architectures, links, power and trust, then does it.

```
kyubey init [DIR]            create .kyubey-hosts.toml and gitignore it
kyubey scan                  measure links between hosts, and our speed to them;
                             saved per Wi-Fi access point or wired gateway; an
                             unknown access point uses the latest scan with the
                             same Wi-Fi name
kyubey hosts                 load, idle cores, power, disk, link speed
kyubey trust [FLAKE]         choose which hosts may build for a project
kyubey build .#foo           build on the best host, bring the result here
kyubey switch [HOST...]      build on the best host, activate on HOST
                             (--mode switch|boot|test|dry-activate)
                             several: build all, then activate one by one
kyubey plan build .#foo      show the options only
kyubey plan switch [HOST]
kyubey plan update [HOST]    what updating each flake input would cost, without
                             touching flake.lock
```

It runs the best plan by itself when that is clear-cut, and asks when plans over
a minute long are close, when it would compile on battery, or when it would upload a lot. `--yes`
and `--on HOST` skip the question. Nothing skips trust.

Build times come from the logs Nix keeps of earlier builds, whatever the version:
first on this machine, then on your other hosts. Packages that two machines have
both built show how fast they are relative to each other, and times are converted
accordingly. With `settings.hydra = true`, packages that none of them has built
are looked up on hydra.nixos.org, which then sees their names. Names that are not
in Nixpkgs are never sent.
Estimates include downloading,
bringing results back, and steps that have to wait for each other. They are still
rough, and corrected per host as kyubey records real builds.

Hosts that the flake lists under `deploy.nodes` are activated with deploy-rs,
others with `nixos-rebuild` on the host itself. Macs are activated the way
`darwin-rebuild switch` does it (`--mode switch` or `dry-activate`).

## When something goes wrong

- A dead connection is noticed within about a minute. kyubey reconnects, trying
  each of the host's addresses, and carries on; Nix keeps what was finished.
- If a host stays away for `settings.reconnect_minutes` (5), kyubey goes on with the
  best plan that does without it, except when one was chosen with `--on`.
- Builds on other hosts stop by themselves within about two minutes of kyubey
  disappearing, however it ended.
- If the connection drops while activating, kyubey reconnects and checks which
  system is running instead of activating again.

Each run is logged to `~/.local/share/kyubey/runs.jsonl`, estimates next to what
really happened, and improves later estimates; `activations.jsonl` has how long
activating took. The logs stay on this machine.

## What gets sent where

- Each host downloads what its own `substituters` have, unless the scan shows
  that sending it from here is faster.
- Results already in the local store are sent to a builder when that is estimated
  to be faster than building them there.
- Paths are sent as one stream. Nix's own copy commands wait for an answer after
  each path, which for the thousands of files describing a system can take an hour
  on a slow link. Estimates use upload and download speed, round trip and the
  number of paths, according to how each transfer works.
- While a host downloads from its caches, the rest is sent to it at the same time
  and waits in a private temporary directory, which removes itself if we go away.
  How fast a host unpacks is read from its own store records by `kyubey scan`, and
  learned from every delivery; for small servers that is the real limit.
- Results go straight from one host to another if the scan found a direct link,
  otherwise through this machine. For that the source host is lent the target's
  ssh key through a forwarded agent: the key itself stays here, and OpenSSH limits
  it to that one hop and two minutes.

kyubey looks at the local store first. If everything is here, or the rest is quick
to do, it does not ask other hosts at all.

## Which hosts can build

kyubey does not define builders, it only picks from what Nix already has:

- this machine
- the machine being switched
- hosts in an active `nix.buildMachines` on any machine it can reach

Being in the hosts file is not enough. Of these, only hosts matching the build's
system are offered, and only those you trust for the project are used.

A machine you only deploy to can be trusted with just its own system (`self` when
asked, or `kyubey trust --self HOST`). It then never builds anything else, even if
it is later added to a `nix.buildMachines`.

For the builds it runs, kyubey overrides `nix.buildMachines` so nothing else gets
work. If the chosen host cannot build some part itself (another architecture,
say), it passes Nix just the entries of that host's `nix.buildMachines` that can.
When that is estimated to be faster, or spares the battery, it also has a trusted
builder take just the packages marked `big-parallel` while the rest is built here.
Nix cannot pass a core limit to such a helper, so hosts with `cores` set are
never helpers.

## Where things live

| What | Where |
|---|---|
| Preferences | `~/.config/kyubey/config.toml`, from the home-manager module |
| Hosts | `.kyubey-hosts.toml`, gitignored; the template documents its fields |
| Trust, scans, build times | `~/.local/share/kyubey/` |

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

## License

GPL-3.0-only, see [LICENSE](LICENSE).
