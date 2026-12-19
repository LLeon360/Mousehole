self: {
  config,
  pkgs,
  lib,
  ...
}:
with lib; let
  cfg = config.programs.mousehole;
  defaultPackage = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
  tomlFormat = pkgs.formats.toml {};
in {
  options.programs.mousehole = with types; {
    enable = mkEnableOption "Mousehole";
    package = mkOption {
      type = with types; nullOr package;
      default = defaultPackage;
      defaultText = literalExpression "inputs.mousehole.packages.${pkgs.stdenv.hostPlatform.system}.default";
      description = ''
        The Mousehole package to use.

        By default, this option will use the `packages.default` as exposed by this flake.
      '';
    };
    systemd = mkOption {
      type = types.bool;
      default = pkgs.stdenv.hostPlatform.isLinux;
      description = "Whether to enable the systemd service for Mousehole on Linux.";
    };
    launchd = mkOption {
      type = types.bool;
      default = pkgs.stdenv.hostPlatform.isDarwin;
      description = "Whether to enable the launchd service for Mousehole on macOS.";
    };
    settings = lib.mkOption {
      inherit (tomlFormat) type;
      default = {};
      example = builtins.fromTOML (builtins.readFile (self + /config.toml));
      description = ''
        Optional configuration written to {file}`$XDG_CONFIG_HOME/mousehole/config.toml`.

        See <https://github.com/LLeon360/Mousehole/blob/main/config.toml>
        for the available options.
      '';
    };
  };

  config = mkIf cfg.enable {
    systemd.user.services.mousehole = lib.mkIf cfg.systemd {
      Unit = {
        Description = "Systemd service for Mousehole";
        Requires = ["graphical-session.target"];
      };
      Service = {
        Type = "simple";
        ExecStart = "${cfg.package}/bin/mousehole daemon";
      };
      Install.WantedBy = [
        (lib.mkIf config.wayland.windowManager.hyprland.systemd.enable "hyprland-session.target")
        (lib.mkIf config.wayland.windowManager.sway.systemd.enable "sway-session.target")
      ];
    };

    launchd.agents.mousehole = lib.mkIf cfg.launchd {
      enable = true;
      config = {
        ProgramArguments = [
          "${cfg.package}/bin/mousehole"
          "daemon"
        ];
        KeepAlive = true;
      };
    };

    home.packages = [
      cfg.package
    ];

    xdg.configFile."mousehole/config.toml" = lib.mkIf (cfg.settings != {}) {
      source = tomlFormat.generate "config.toml" cfg.settings;
    };
  };
}
