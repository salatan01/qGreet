{ repo, user }:
# The /etc/profile a system with `services.qgreet` enabled would install.
#
# Fetch through the git fetcher, not the path fetcher: an absolute `path:` input
# copies the *entire* working tree, `.gitignore` included, so `builtins.getFlake
# (toString repo)` drags the multi-gigabyte `target/` build dir into the store and
# fails with ENOSPC on a nearly full disk. `git+file://` copies only tracked files
# (plus uncommitted edits to them) and skips ignored output like `target/`.
let
  f = builtins.getFlake "git+file://${repo}";
  c = f.inputs.nixpkgs.lib.nixosSystem {
    system = "x86_64-linux";
    modules = [
      f.nixosModules.default
      {
        services.qgreet.enable = true;
        services.qgreet.autologin.user = user;
        programs.niri.enable = true;
        users.users.${user}.isNormalUser = true;
        system.stateVersion = "26.05";
      }
    ];
  };
in
c.config.environment.etc.profile.text
