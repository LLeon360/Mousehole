# Nix Flake Usage

## Run

```bash
nix run github:LLeon360/Mousehole

# With params
nix run github:LLeon360/Mousehole -- --help

```

## Home-manager module

Add input:

```nix
inputs = {
    mousehole.url = "github:LLeon360/Mousehole";
}
```

Optional: add [our binary cache](https://app.cachix.org/cache/mousehole) to allow a faster package install.

```nix
nixConfig = {
    extra-substituters = [
        "https://mousehole.cachix.org/"
    ];
    extra-trusted-public-keys = [
      "mousehole.cachix.org-1:KlE2AEZUgkzNKM7BIzMQo8w9yJYqUpor1CAUNRY6OyM="
    ];
};
```

Enable mousehole:

``` nix
{
  inputs,
  ...
}: {
  # Add the Home Manager module
  imports = [inputs.mousehole.homeManagerModules.default];

  programs.mousehole = {
    enable = true;
    # systemd = false;
    # package = inputs.mousehole.packages.${pkgs.stdenv.hostPlatform.system}.default
    # Optional configuration in nix syntax, see config.toml for available options
    # settings = { };
    };
  };
}

```
