# herdr-slurm

Live Slurm and PBS/OpenPBS job monitor sidebar for [herdr](https://herdr.dev).
Polls each configured cluster over SSH and renders a compact job table in a
split pane. Implemented in Rust.

## Features

- Per-machine status: job ID, name, account, state, elapsed time, nodes, and
  pending reason / node list, colored by state (green RUNNING, yellow
  PENDING, red FAILED/CANCELLED/TIMEOUT).
- Width-adaptive table: full (≥96 cols), medium (≥64), compact (below),
  re-measured on every poll.
- 20 s polling, `r` to refresh immediately, `q` to quit.
- Multiple clusters: one `[[machine]]` block each.
- Graceful degradation: unreachable machines and scheduler errors are shown
  inline instead of killing the pane.
- **Native sidebar integration, always on**: a detached background daemon
  reports a `$scheduler` token per machine with
  `herdr workspace report-metadata`, delivered over ssh straight to the
  herdr server on the cluster — no jobs pane required, and no `herdr
  machine` label has to match. The daemon is spawned by herdr's
  `[[startup]]` hook (and re-spawned by the pane if needed); it polls the
  configured scheduler every 20 s per cluster while herdr is up. A machine
  without a reachable herdr server gets no token (tokens are never written
  to local workspaces). Add it to your Space rows in `config.toml`:

  ```toml
  [ui.sidebar.spaces]
  rows = [
    ["state_icon", "workspace"],
    ["branch", "git_status"],
    [{ token = "$scheduler", fg = "#94e2d5", dim = false }],
  ]
  ```

  `$slurm` is also emitted for compatibility with existing sidebar configs.
  The tokens expire ~90 s after the last poll, so they disappear cleanly if
  the daemon dies. `herdr-slurm stop` shuts the daemon down (or delete
  `daemon.heartbeat` in the plugin state dir); the startup hook starts it
  again on the next herdr launch. (A full third sidebar *section* like
  Machines/Agents is not possible via the plugin API; only row tokens are
  supported.)

## Install / link

```sh
cargo build --release
herdr plugin link /path/to/herdr-slurm
herdr plugin pane open --plugin ivan.herdr-slurm --entrypoint jobs-windows
```

On linux/macos the entrypoint is `jobs`. `herdr plugin install` from GitHub
runs `cargo build --release` automatically via the manifest `[[build]]` step.

## Configuration

```sh
herdr plugin config-dir ivan.herdr-slurm
```

Edit `machines.toml` (auto-created from a template on first run):

```toml
[[machine]]
name = "MyCluster"          # display label (pane heading)
host = "login.example.org"
scheduler = "slurm"         # "slurm" (default) or "pbs"
scheduler_user = "queue-user"
# scheduler_command = "/path/to/squeue" # optional; executable only
# ssh_user = "login-user"   # optional; prefer ~/.ssh/config
# session = "agents"        # herdr session on the cluster; default if omitted
# slurm_conf = "~/slurm-custom/slurm/custom_slurm.conf" # optional; exported as SLURM_CONF
```

`scheduler_user` selects the jobs shown. `ssh_user`, when set, controls only
the SSH identity; otherwise `host` is passed directly to SSH so `~/.ssh/config`
can select the login. Existing configs remain valid: omitted `scheduler`
defaults to `slurm`, and `user` remains an alias for `scheduler_user`.
SSH must work non-interactively (`BatchMode=yes`) — key-based auth required.

`name` is display-only; the sidebar token is reported over ssh to the herdr
server on the cluster itself (pinned to `session` when set), so no `herdr
machine` label needs to match. A machine without a reachable herdr server
simply reports nothing; tokens never land on local workspaces.

An invalid `[[machine]]` entry is skipped, not fatal. The pane prints
`herdr-slurm: skipping machine '<name>': <reason>` and keeps rendering every
valid cluster. Only an unparseable file (`invalid TOML in <path>`) or a file
with no valid entries left (`invalid config in <path>: no valid machines; ...`)
blanks the pane.

For ALCF PBS systems such as Aurora:

```toml
[[machine]]
name = "Aurora"
host = "aurora"             # SSH config alias
scheduler = "pbs"
scheduler_user = "your-alcf-username"
scheduler_command = "/opt/pbs/bin/qstat"
```

`scheduler_command` selects the remote scheduler executable when it is not on
the noninteractive SSH `PATH`. It defaults to `squeue` for Slurm and `qstat`
for PBS. Set an executable name or path only; shell syntax and arguments are
rejected.

PBS queries use `<scheduler_command> -f -F json`, then filter `Job_Owner`
locally, falling back to `euser` and `Variable_List.PBS_O_LOGNAME`. The parser
maps PBS states to the shared display states, tolerates common non-standard
`qstat` JSON values, and reads walltime, account/project, node count (`nodect`
or `select`), comments, and `exec_host`. Each
remote query is terminated after 15 seconds.
Scheduler capture retains at most 8 MiB of stdout and 1 MiB of stderr while
continuing to drain both streams, then reports oversized output as an error.

`storage` (optional) lists remote paths whose disk use the desktop mod's
cluster strip shows (`herdr-slurm cluster`):

```toml
storage = ["$HOME", "/mnt/scratch", "/project/my-proj"]
```

Each path must be non-empty, use only `[A-Za-z0-9_./~$-]`, and contain no
`..` segment; `$HOME`/`$USER` and a leading `~` expand on the cluster. An
invalid path skips the machine with a warning. When omitted, the defaults are
`$HOME`, `/scratch`, `/mnt/scratch` and `/project` (missing paths are skipped).

`slurm_conf` (optional) points the remote Slurm tools at another config file.
Some clusters refuse `sacctmgr` and `sreport` under the default config, and
`herdr-slurm projects` needs both:

```toml
slurm_conf = "~/slurm-custom/slurm/custom_slurm.conf"
```

When set, every remote script for that machine (the job query behind the
pane, the daemon and `snapshot`, plus `job`, `action`, `final`, `cluster` and
`projects`) starts with `export SLURM_CONF="<value>"; `, with a leading `~`
rewritten to `$HOME`. The value follows the `storage` path rules; an invalid
one skips the machine with `invalid slurm_conf '<value>'`. Machines without
the key run exactly the commands they ran before.

## Actions

| Action | What it does |
|---|---|
| `ivan.herdr-slurm.open` | Open/focus the Scheduler Jobs sidebar pane (resized to 50 cols) |
| `ivan.herdr-slurm.refresh` | One-shot scheduler snapshot, printed to stdout |

Example keybinding (in herdr config):

```toml
[[keys.command]]
key = "prefix+m"
type = "plugin_action"
command = "ivan.herdr-slurm.open-windows" # use ...open on linux/macos
description = "Scheduler jobs sidebar"
```

## Subcommands

| Command | What it does |
|---|---|
| `herdr-slurm` (no argument) | Interactive job table for a herdr pane |
| `herdr-slurm open` | Open/focus the jobs sidebar pane |
| `herdr-slurm refresh` | One-shot snapshot of every machine, printed as text |
| `herdr-slurm snapshot` | Poll every machine once in parallel, print one JSON document |
| `herdr-slurm job <machine> <id> [--lines N] [--gpu]` | One job as JSON: state, allocation, log paths and tails (N lines, default 50, max 500), step usage; `--gpu` adds live GPU use |
| `herdr-slurm action <machine> <id> <cancel\|requeue\|hold\|release>` | Run `scancel`/`scontrol` (Slurm) or `qdel`/`qrerun`/`qhold`/`qrls` (PBS) and print `{error, ok, output}` |
| `herdr-slurm final <machine> <id>...` | Final state and exit code of up to 50 ended jobs; unresolved ids give `UNKNOWN`. Slurm also gives `stdout`, `stderr`, `workdir`, `command` (while `scontrol` still knows the job) and `submit_line` (`sacct` SubmitLine, Slurm 21.08+) |
| `herdr-slurm resubmit <machine> <workdir> <sbatch line>` | Slurm only: `cd <workdir> && sbatch --parsable ...` with the given `sbatch ...` line; prints `{error, ok, job_id, output}` |
| `herdr-slurm cluster` | Per machine: free/total GPUs per partition, pending start estimates, storage use and quota |
| `herdr-slurm projects` | Per Slurm machine: active projects (accounts) with CPU/GPU hours used and awarded, 30-day use, your own 30-day GPU hours, project storage quota, and your user storage quotas |
| `herdr-slurm start` / `stop` | Start / stop the background sidebar-token daemon |
| `herdr-slurm daemon` | The daemon itself (spawned by `start`) |

## Notes

- Slurm data comes from `squeue`; PBS data comes from `qstat`. Historical jobs
  are not shown.
- `projects` reads `sshare`, `sacctmgr` and `sreport`, plus the site tools
  `sprojects`, `myquota` and `perunfsusage` where the cluster has them (one
  ssh per machine, 60 s cap). PBS machines report `"unsupported": "pbs"`.
  [RECIPE.md](RECIPE.md) lists the fields and where each comes from.
- Requirements: Rust toolchain (to build), OpenSSH client on PATH, and either
  `squeue` or JSON-capable `qstat` on each remote cluster.

## herdr desktop app mod

`mods/slurm/` is a side-panel mod for the [herdr desktop app](https://herdr.dev/app/docs/):
the same per-cluster job table, beside Files, Git and Skills. It reuses your
`machines.toml` through `herdr-slurm snapshot`, which polls every machine once
in parallel and prints one JSON document. See [RECIPE.md](RECIPE.md).

![Slurm Jobs](preview.png)

Install:

```sh
cargo install --path . --locked             # puts herdr-slurm (with job/action/final/cluster/projects) on PATH
cp -R mods/slurm ~/.config/herdr-app/mods/
herdr-app check ~/.config/herdr-app/mods/slurm
```

Or ask your herdr agent: *"add the mod at github.com/ivanvykopal/herdr-slurm"*.

Show it as a panel: add `{ "id": "slurm", "type": "block", "content": { "mod": "slurm" } }`
to your layout's `panel-body` stack and a top-bar button that runs
`layout.select {stack:"panel-body", child:"slurm"}` and `layout.show {id:"panel"}`
(RECIPE.md has the details). Without a layout edit, open it as a tab instead:
`herdr-app do tab.new --name Slurm --mod slurm`. Binary not on PATH:
`--props '{"bin":"C:\\path\\herdr-slurm.exe"}'`.

It polls every 20 s, has a Refresh button, folds per machine, and drops columns
below 640/420 px. Unreachable clusters and config errors show inline. Under
each open Slurm machine it shows GPU headroom, storage bars (with your quota %
where a quota tool reports one) and a Projects block with compute hours, and
it notifies when an award or a quota reaches 90 %.
