# `ramekin gc`, run by `sh -c` in a short-lived container with the store
# volume writable and nothing else mounted. It keeps each repo's current
# dev profile and the bash beside it, drops their older generations, and
# collects everything else in the store.
set -eu
dir=/nix/var/ramekin
if [ -d "$dir" ]; then
  for link in "$dir"/*-link; do
    [ -L "$link" ] || continue
    # `<profile>-<n>-link`: a generation of `<profile>`.
    profile=${link%-*-link}
    if [ "$(readlink "$profile" 2>/dev/null)" != "${link##*/}" ]; then
      rm -f "$link"
    fi
  done
fi
nix store gc
