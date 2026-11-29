# The harness flake's placeholder `project` input. Ramekin overrides that
# input with the workspace every session, so this is only what a repo
# without a flake of its own looks like: no outputs, so no devShell, and
# the harness tools alone.
{
  outputs = _: { };
}
