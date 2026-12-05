# NixOS module. The module installs, wires autologin and starts the greeter.
# It deliberately does NOT own user settings: those live in ~/.config/qgreet/config.json
# (so a future settings daemon can edit them). `settings` only writes lowest-priority
# system defaults to /etc/qgreet/config.json.
self:
{ config, lib, pkgs, ... }:
let
  cfg = config.services.qgreet;
  json = pkgs.formats.json { };
in
{
  options.services.qgreet = {
    enable = lib.mkEnableOption "qGreet swipe-up greeter";

    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      defaultText = lib.literalExpression "inputs.qgreet.packages.\${system}.default";
      description = "The qGreet package.";
    };

    autologin = {
      enable = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = "Autologin on tty1 and exec niri-session (replaces the login manager).";
      };
      user = lib.mkOption {
        type = lib.types.str;
        example = "nightkat";
        description = "User to log in automatically.";
      };
    };

    settings = lib.mkOption {
      type = json.type;
      default = { };
      example = { videoDirectory = "~/qSets/qGreet"; volume = 20; };
      description = "System-wide defaults written to /etc/qgreet/config.json (overridden by the user's file).";
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [{
      assertion = config.programs.niri.enable;
      message = "services.qgreet needs programs.niri.enable = true (it is started by niri.service and the autologin execs niri-session).";
    }];

    environment.systemPackages = [ cfg.package ];

    environment.etc."qgreet/config.json" = lib.mkIf (cfg.settings != { }) {
      source = json.generate "qgreet-config.json" cfg.settings;
    };

    # tty1 autologin -> niri-session (no display manager anywhere)
    services.getty.autologinUser = lib.mkIf cfg.autologin.enable cfg.autologin.user;
    environment.loginShellInit = lib.mkIf cfg.autologin.enable ''
      if [ "$USER" = "${cfg.autologin.user}" ] && [ "$(tty)" = "/dev/tty1" ] && [ -z "$WAYLAND_DISPLAY" ]; then
        exec niri-session
      fi
    '';

    # Started by niri-session once the compositor is up. Fail-open policy lives in qgreetd;
    # systemd only restarts it if the *supervisor itself* dies abnormally.
    systemd.user.services.qgreet = {
      description = "qGreet greeter";
      wantedBy = [ "niri.service" ];
      after = [ "niri.service" "pipewire.service" "wireplumber.service" ];
      wants = [ "pipewire.service" "wireplumber.service" ];
      unitConfig = {
        StartLimitIntervalSec = 60;
        StartLimitBurst = 3;
      };
      serviceConfig = {
        Type = "notify";
        NotifyAccess = "main";
        ExecStart = "${cfg.package}/bin/qgreetd";
        Restart = "on-failure";     # exit 0 (unlock / fail-open) is never restarted
        RestartSec = "300ms";
        TimeoutStartSec = "15s";
        KillMode = "control-group";
        Slice = "session.slice";
      };
    };
  };
}
