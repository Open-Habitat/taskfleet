# taskfleet

Canonical Taskfleet command-line package. It contains the sole CLI parser,
dispatcher, and execution engine and installs only the `taskfleet` binary.
Worker creation uses `git` and `tmux`, plus `workmux` by default. Opt in to
`run create --worker-launch direct` to start a local pane without Workmux.
Neither path depends on Homebase or a private create script.

The package depends on the exact same version of `taskfleet-core` and is the
sole binary package in the workspace.

Licensed under MIT. See the repository `LICENSE` file.
