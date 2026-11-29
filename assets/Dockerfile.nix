# The bootstrap image for `toolchain "nix"`: a static nix and CA certs, and
# nothing else. Every tool, the agents included, comes from the harness
# flake and the project's own flake, built into the `ramekin-nix` store
# volume mounted at /nix. See docs/ideas/nix-redesign.md.

# A static nix, installed outside /nix so an empty store volume works. Each
# rebuild takes the latest build of nix's master branch. Only the stage
# for the target architecture is built.
FROM alpine:3 AS nix-amd64
ADD --chmod=755 https://hydra.nixos.org/job/nix/master/buildStatic.nix-cli.x86_64-linux/latest/download-by-type/file/binary-dist /nix-static

FROM alpine:3 AS nix-arm64
ADD --chmod=755 https://hydra.nixos.org/job/nix/master/buildStatic.nix-cli.aarch64-linux/latest/download-by-type/file/binary-dist /nix-static

ARG TARGETARCH
FROM nix-${TARGETARCH} AS nix

# Alpine is only a shell and a CA bundle: nothing in a session runs against
# its libc. The bash `nix develop` starts in comes from the store too: the
# build phase links the devShell's own.
FROM alpine:3
COPY --from=nix /nix-static /usr/local/bin/nix

# Single-user nix as root. Docker's default seccomp profile blocks the user
# namespaces nix's build sandbox needs, so builds run unsandboxed (N1 in the
# redesign's threat model). A flake's `nixConfig` can't add substituters or
# keys. The agent container mounts the store read-only and opens it as a
# read-only local store, which reads the database file alone, so the build
# container mustn't leave writes behind in a WAL.
RUN mkdir -p /etc/nix && printf '%s\n' \
      'experimental-features = nix-command flakes read-only-local-store' \
      'accept-flake-config = false' \
      'sandbox = false' \
      'build-users-group =' \
      'use-sqlite-wal = false' \
      > /etc/nix/nix.conf \
    && nix --version

ENV NIX_SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt

# Claude Code refuses --dangerously-skip-permissions when running as root
# unless IS_SANDBOX=1 acknowledges the sandbox. The container is the sandbox.
ENV IS_SANDBOX=1

# Tells host config mounted into the container (extensions, hooks) that it's
# inside ramekin.
ENV RAMEKIN=1

WORKDIR /workspace
