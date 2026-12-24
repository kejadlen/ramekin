# The nix build phase, run by `sh -c` in a short-lived container with the
# store volume writable and the workspace and harness read-only. It builds
# the harness shell named after the session's agent (`$RAMEKIN_AGENT`), or
# `default` when the harness has none, into a per-repo profile, and links
# the bash the agent container enters it with beside it.
#
# `$RAMEKIN_STAMP` fingerprints everything the build reads (the harness
# dir, the repo's tracked nix files, the agent). When it matches the stamp
# beside an existing profile, the build is skipped; `$RAMEKIN_REBUILD`
# forces it.
#
# Usage: <harness dir> <profile path> [nix flags...]
set -eu
harness=$1
profile=$2
shift 2

if [ -z "${RAMEKIN_REBUILD:-}" ] && [ -e "$profile" ] && [ -e "$profile-bash" ] \
  && [ "$(cat "$profile.stamp" 2>/dev/null)" = "$RAMEKIN_STAMP" ]; then
  echo "ramekin: nix environment is up to date" >&2
  exit 0
fi

system=$(nix eval --raw --impure --expr builtins.currentSystem)
# The agent name reaches nix through the environment, never through the
# expression text.
shell=$(nix eval --raw --impure "$harness#devShells.$system" "$@" --no-write-lock-file \
  --apply 's: let a = builtins.getEnv "RAMEKIN_AGENT"; in if builtins.hasAttr a s then a else "default"')
echo "ramekin: building the harness's $shell shell for $system" >&2

mkdir -p "$(dirname "$profile")"
nix develop "$harness#$shell" "$@" --no-write-lock-file --profile "$profile" -c true

bash=$(nix eval --raw "$harness#devShells.$system.$shell.stdenv.shell" "$@" --no-write-lock-file)
nix build --out-link "$profile-bash" "${bash%/bin/bash}"
printf '%s' "$RAMEKIN_STAMP" > "$profile.stamp"
