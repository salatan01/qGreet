#!/usr/bin/env bash
# M7 regression: tty1 autologin must hand off to niri-session without re-entry.
# niri-session re-execs a login shell, which re-sources /etc/profile. Its -l
# argument is the contract that skips another re-exec. Without it, loginShellInit
# calls niri-session again forever and niri never starts.
set -euo pipefail

fail() { echo "FAIL: $*" >&2; exit 1; }
skip() { echo "SKIP: $*"; exit 0; }

command -v unshare >/dev/null 2>&1 || skip "unshare is not available"
unshare -rm true 2>/dev/null || skip "user+mount namespaces are unavailable"
unshare -rpfm --mount-proc true 2>/dev/null || skip "private PID namespace is unavailable"

repo=$(cd "$(dirname "$0")/.." && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/bin"

user=tester
profile=$tmp/profile
counter=$tmp/counter
: >"$counter"

# Render the real /etc/profile from the NixOS module with qGreet autologin on.
nix eval --impure --raw --expr \
  "import $repo/tests/render-profile.nix { repo = \"$repo\"; user = \"$user\"; }" \
  >"$profile" 2>/dev/null || fail "could not render /etc/profile from the module"

# Satisfy the hook's tty1 check. Keep the real niri-session login-shell re-exec
# contract and instrument only its invocations/start point.
printf '#!/bin/sh\necho /dev/tty1\n' >"$tmp/bin/tty"
cat >"$tmp/bin/niri-session" <<'EOF'
#!/bin/sh
echo "entry:$*" >>"$COUNTER"
if [ -n "$SHELL" ] && grep -q "$SHELL" /etc/shells; then
  if [ "$1" != '-l' ]; then
    exec bash -c "exec -l '$SHELL' -c '$0 -l $*'"
  else
    shift
  fi
fi
echo niri >>"$COUNTER"
exit 0
EOF
chmod +x "$tmp/bin/tty" "$tmp/bin/niri-session"

bash_bin=$(readlink -f "$(grep -m1 'bash' /etc/shells)")
[ -x "$bash_bin" ] || fail "no bash in /etc/shells to use as the login shell"
PATH="$tmp/bin:/run/current-system/sw/bin:/usr/bin:/bin"
out=$tmp/out

# PID namespace contains the known-bad infinite loop; mount namespace lets us
# bind the rendered profile over /etc/profile without changing the host.
unshare -rpfm --mount-proc sh -c '
  mount --bind "$1" /etc/profile || exit 97
  exec timeout 5 env -i HOME="$2" USER="$3" SHELL="$4" TERM=dumb \
    PATH="$5" COUNTER="$6" __NIXOS_SET_ENVIRONMENT_DONE=1 \
    "$4" --login -c "echo REACHED_BODY"
' sh "$profile" "$tmp" "$user" "$bash_bin" "$PATH" "$counter" >"$out" 2>&1 || true

entries=$(grep -c '^entry:' "$counter" || true)
starts=$(grep -c '^niri$' "$counter" || true)
[ "${entries:-0}" -eq 1 ] \
  || fail "expected one niri-session invocation with -l, got ${entries} entries"
grep -q '^entry:-l$' "$counter" \
  || fail "the hook did not call niri-session with -l to skip its login-shell re-exec"
[ "${starts:-0}" -eq 1 ] || fail "niri-session did not reach the compositor start"
grep -q REACHED_BODY "$out" \
  && fail "exec did not replace the login shell (the hook is not actually exec'ing)"

echo "PASS: tty1 autologin invokes niri-session -l once and reaches niri"
