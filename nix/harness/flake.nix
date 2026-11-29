# A starting point for the harness flake: the tools every ramekin session
# gets, layered over the project's own devShell. Copy it into
# ~/.config/ramekin/ (or symlink it there from dotfiles), lock it with
# `nix flake lock`, and edit freely. Bumping the tools is `nix flake
# update` there. See docs/ideas/nix-redesign.md.
{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

    # Placeholder. Ramekin overrides it with the workspace every session
    # (`--override-input project /workspace/<slug>`); a repo without a
    # flake keeps this empty one.
    project.url = "github:kejadlen/ramekin?dir=nix/empty-project";

    # ranger isn't in nixpkgs (nixpkgs' `ranger` is the file manager), so
    # it comes from its releases. `nix flake update` moves it to the latest.
    ranger-x86_64-linux = {
      url = "https://github.com/kejadlen/ranger/releases/latest/download/ranger-x86_64-unknown-linux-gnu.tar.gz";
      flake = false;
    };
    ranger-aarch64-linux = {
      url = "https://github.com/kejadlen/ranger/releases/latest/download/ranger-aarch64-unknown-linux-gnu.tar.gz";
      flake = false;
    };
  };

  outputs =
    { nixpkgs, project, ... }@inputs:
    let
      forLinux = nixpkgs.lib.genAttrs [
        "aarch64-linux"
        "x86_64-linux"
      ];
    in
    {
      devShells = forLinux (
        system:
        let
          pkgs = import nixpkgs {
            inherit system;
            config.allowUnfreePredicate = pkg: nixpkgs.lib.getName pkg == "claude-code";
          };

          # The release binary links against glibc; patch it to nix's.
          ranger = pkgs.stdenv.mkDerivation {
            pname = "ranger";
            version = "latest";
            src = inputs."ranger-${system}";
            nativeBuildInputs = [ pkgs.autoPatchelfHook ];
            buildInputs = [ pkgs.stdenv.cc.cc.lib ];
            installPhase = "install -Dm755 ranger $out/bin/ranger";
          };

          # Every shell's tools, for each agent.
          tools = with pkgs; [
            # Version control.
            git
            jujutsu

            # Search, diff, and the rest of the old image.
            bc
            curl
            difftastic
            dotslash
            fd
            jq
            just
            nodejs
            ranger
            ripgrep
            zizmor
          ];

          # The project's devShell, or a bare one when the repo has no flake
          # or no linux devShell. mkShell's stdenv brings a C compiler,
          # make, and coreutils, as build-essential did in the image.
          projectShell = project.devShells.${system}.default or (pkgs.mkShell { });

          # The repo's shell stays as the repo wrote it: its env vars and
          # shellHook are untouched, and the harness packages go after its
          # own, so the repo's pinned node or git stays first on PATH.
          #
          # One shell per agent, named like ramekin's agent, so a session
          # gets only the agent it runs. Ramekin enters the shell named
          # after the session's agent, and `default` (tools only) for an
          # agent with no shell here.
          shellWith =
            agentPackages:
            projectShell.overrideAttrs (old: {
              nativeBuildInputs = (old.nativeBuildInputs or [ ]) ++ agentPackages ++ tools;
            });
        in
        {
          default = shellWith [ ];
          pi = shellWith [ pkgs.pi-coding-agent ];
          claude = shellWith [ pkgs.claude-code ];
        }
      );
    };
}
