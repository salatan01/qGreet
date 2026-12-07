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
    assertions = [
      {
        assertion = config.programs.niri.enable;
        message = "services.qgreet needs programs.niri.enable = true (it is started by niri.service and the autologin execs niri-session).";
      }
      {
        assertion = !cfg.autologin.enable || cfg.autologin.user != "";
        message = "services.qgreet.autologin.user must be set when autologin is enabled.";
      }
      {
        assertion = !cfg.autologin.enable || (config.users.users ? ${cfg.autologin.user});
        message = "services.qgreet.autologin.user must name a defined user.";
      }
    ];

    environment.systemPackages = [ cfg.package ];

    environment.etc."qgreet/config.json" = lib.mkIf (cfg.settings != { }) {
      source = json.generate "qgreet-config.json" cfg.settings;
    };

    # tty1 autologin -> niri-session (no display manager anywhere)
    services.getty.autologinUser = lib.mkIf cfg.autologin.enable cfg.autologin.user;
    # Direct tty1 login into niri. niri-session re-execs the login shell before
    # starting the compositor; its `-l` argument tells that shell to skip another
    # re-exec, so this profile hook is not called recursively.
    environment.loginShellInit = lib.mkIf cfg.autologin.enable ''
      if [ "$USER" = "${cfg.autologin.user}" ] && [ "$(tty)" = "/dev/tty1" ] \
         && [ -z "$WAYLAND_DISPLAY" ]; then
        exec niri-session -l
      fi
    '';

    # Started by niri-session once the compositor is up. Fail-open policy lives in qgreetd;
    # systemd only restarts it if the *supervisor itself* dies abnormally.
    systemd.user.services.qgreet = {
      description = "qGreet greeter";
      wantedBy = [ "niri.service" ];
      # Requisite (not Requires): a manual `systemctl --user start qgreet` while niri
      # is inactive fails cleanly instead of pulling up a second compositor; in the
      # normal session start niri pulls qgreet in the same transaction (verified).
      requisite = [ "niri.service" ];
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
        Restart = "on-failure";         # a crash restarts; a clean exit does not
        # A fail-open exit 0 happens before READY=1 (no video dir, no layer-shell).
        # systemd treats that as a failed start, so without this key Restart=on-failure
        # would restart a healthy fail-open greeter into the burst limit. Verified.
        RestartPreventExitStatus = 0;
        RestartSec = "300ms";
        # The supervisor withholds READY=1 for up to 25 s when the renderer
        # reports no outputs yet (compositor still bringing a monitor up), so the
        # unit start timeout must outlast that cap. 40 s > 25 s + slack.
        TimeoutStartSec = "40s";
        KillMode = "control-group";
        Slice = "session.slice";
      };
    };
  };
}
