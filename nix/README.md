# Nix

Run Mousehole without installing it:

```sh
nix run github:LLeon360/Mousehole
nix run github:LLeon360/Mousehole -- --help
```

There is no binary cache, so Nix builds Mousehole from source the first time.

## Home Manager

Add the flake to your inputs:

```nix
inputs.mousehole.url = "github:LLeon360/Mousehole";
```

Then import the module and enable it:

```nix
{ inputs, ... }:
{
  imports = [ inputs.mousehole.homeManagerModules.default ];

  programs.mousehole = {
    enable = true;
    # The options in config.toml at the root of this repository, in Nix syntax
    # settings = { port = 4242; };
  };
}
```

Mousehole cannot save changes made in its window while `settings` is used, because
Home Manager links the configuration from the read-only Nix store.

On Linux this also installs a systemd user service, and on macOS a launchd agent. Set
`systemd = false` or `launchd = false` to start Mousehole yourself. The service starts
automatically only in Hyprland and Sway sessions that Home Manager manages.
