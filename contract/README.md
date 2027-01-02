# Host contract

Version 1 of the JSON interface between the LimaNix client and `lmx`. The client
runs `lmx` commands over management SSH, using `sudo` for privileged access.

For command usage, see the [lmx guide](https://docs.limanix.dev/inside/lmx) and
[command reference](https://docs.limanix.dev/reference/lmx).

## Responses

Most commands return one JSON object on one line:

```json
{"contract": 1, "ok": true, "data": {}}
{"contract": 1, "ok": false, "error": {"code": "disk.low", "message": "…", "details": {}}}
```

- Check `contract` before decoding the payload; reject unsupported versions.
- `ok: true` requires non-null `data`; `ok: false` requires non-null `error`.
- Use `error.code` in code and `error.message` for display. `details` is
  optional.
- In status, `null` means unavailable; `[]` means a known empty list. A missing
  generation marker also gives `null`, without a problem record.
- A one-shot command that returns no envelope has failed.

`lmx apply --follow --json` and `lmx op watch ID --json` return events followed
by the final response. See [Apply](#apply) and [Operations](#operations).
`lmx net listeners --watch --json` opens a continuous
[listener stream](#network-listeners) with a versioned initial snapshot.

## Commands and examples

Payload types and error codes are defined in
[lmx-model](../crates/lmx-model/src/). The examples below are checked by Rust
tests.

| Command | Result | Examples |
| -- | -- | -- |
| `status` | Generations, disk, interfaces, failed units and daemon state | [Complete](v1/status.json), [partial](v1/status-partial.json) |
| `status --wait converged -g GENERATION` | Status once the requested generation is booted, healthy and finalized | [Finalize failed](v1/wait-finalize-failed.json) |
| `op` | Active runs in `operations` | [List](v1/op.json) |
| `op show ID` | One active or recently completed run | [Run](v1/op-show.json) |
| `op watch ID [--output]` | Initial snapshot, updates and the terminal run | [With output](v1/op-watch.jsonl) |
| `history [KIND] [--limit N]` | Completed runs in `operations`, newest completion first | [History](v1/history.json) |
| `store reserve` | `before`, `after`, `freed_bytes`, `collected` | [Enough room](v1/store-reserve.json), [disk low](v1/store-reserve-disk-low.json) |
| `apply -g GENERATION` | `generation` and `state`: `running` or `restart_required` | [Built](v1/apply-restart-required.json), [build failed](v1/apply-build-failed.json), [mismatch](v1/apply-generation-mismatch.json), [followed](v1/apply-follow.jsonl) |
| `apply cancel -g GENERATION` | `cancelled`: whether a matching apply was running | [Cancelled](v1/apply-cancel.json) |
| `doctor` | `checks` with findings and hints | [Doctor](v1/doctor.json) |
| `net check PORT` | `port`, `protocol` and `checks` | [Port check](v1/net-check.json) |
| `net listeners` | Listening sockets and visible processes | [Snapshot](v1/net-listeners.json) |
| `net listeners --watch` | Initial snapshot followed by changes | [Stream](v1/net-listeners-watch.jsonl) |
| `version` | Binary `version` and `contract` version | [Version](v1/version.json) |

`doctor` and `net check` use the same check records: `check`, `status`,
`message` and optional `hint`. Status is `ok`, `warning`, `failed` or `unknown`.
Only `failed` makes the command exit with status 1; `unknown` means the caller
lacks permission to check. Their successful JSON envelope still carries the
findings in `data.checks`.

## Network listeners

`lmx net listeners --json` returns `data.listeners`, one entry per TCP socket in
`LISTEN` or UDP socket without a peer. An empty list means no such sockets were
found. The command reads the guest's `/proc` directly and works without `lmxd`.
Use `lmx net check PORT` to diagnose access from the Mac.

| Field | Meaning |
| -- | -- |
| `protocol`, `address`, `port` | `tcp` or `udp`, local IPv4 or IPv6 address and port. Wildcard addresses stay `0.0.0.0` or `::` |
| `inode` | Socket inode, distinguishing sockets bound to the same address and port |
| `uid`, `user` | Socket creator's UID and name from `/etc/passwd`, or `null` for an unknown name |
| `processes` | Visible holders in PID order, each with `pid` and `command` (the process name, or `null` if unavailable) |
| `processes_complete` | False if the process scan was incomplete or a holder's name could not be read |

The scan uses the caller's permissions. If it cannot inspect a process's file
descriptors, every socket gets `processes_complete: false`. If only a process
name is unavailable, this affects just the sockets held by that process. In text
output, `?` marks incomplete information. Use `sudo lmx net listeners` to see
processes owned by other users.

### Watching listeners

`lmx net listeners --watch --json` writes JSON Lines. Read the first `snapshot`
event, check `contract` and replace the local view with `listeners`. Each
subsequent event contains the fields of a single listener. Match sockets by
`(protocol, port, address, inode)` within this stream.

- `listening` adds a newly observed socket.
- `changed` replaces its details, for example when a worker inherits the socket.
- `closed` removes the socket and carries its last known details.

The command samples once per second. It emits closures before additions, stays
silent between changes and can miss sockets that open and close between samples.
Each connection starts with a fresh snapshot. There is no final success
response.

Missing IPv6 tables are allowed. If a required table is missing or a table
cannot be read or parsed, the command emits a `listeners.unavailable` error
envelope and exits with status 1. A failed sample produces no changes. After a
disconnect or failure, restart the watch and replace the local view.

## Status and convergence

Compare `generations.desired` (selected by the host), `built` (system profile)
and `booted` (running system). Unreadable facts are reported in `problems`;
other facts remain available even when `lmxd` cannot be reached.

Generation conditions are `OutOfDate` (build needed), `RestartRequired` (restart
needed), `Degraded` (health check failed) and `Converged` (healthy and
finalized). `DiskLow` reports low store space.

Generation conditions may be temporarily absent while finalizing. Completion
requires an explicit `Converged`, not just the absence of failures.

`FinalizeFailed` means the booted generation is healthy but cleanup or boot
entry updates failed. The generation remains usable and `lmxd` retries later.
The wait command returns `finalize.failed` immediately for that generation.
Otherwise, an expired wait reports `system.degraded` or `wait.timeout`, with the
last conditions in `error.details.conditions`. If the daemon never answers, it
returns `owner.unavailable`.

## Operations

Use `lmx op` to find a run ID. `op show ID` reads a snapshot. `op watch ID`
subscribes to the same run. Neither starts, joins as a requester, replaces or
cancels work. Disconnecting a watcher leaves the operation running.

A run covers one accepted operation. Concurrent requests that share a collection
or apply share its ID. Each new attempt has a new ID, even for the same
generation. Pass the complete `run_id` unchanged. The `task` label can repeat
after a daemon restart.

| Field | Meaning |
| -- | -- |
| `run_id`, `task`, `kind` | Run ID, daemon task name and operation kind |
| `generation` | Target generation for system operations, when known |
| `state` | `pending`, `running`, `success`, `failed` or `cancelled` |
| `step` | Current or last apply phase, once reached |
| `started_at`, `duration_ms` | Unix milliseconds at admission and elapsed milliseconds including queue time |
| `error_code`, `exit_code` | Stable failure code and failing process exit code when available |

`SystemApply` covers validation, reserve, build and environment installation.
During a queued build its state can return to `pending`. A successful apply
prepares the next boot. The Mac selects the generation and restarts the VM.
Check [convergence](#status-and-convergence) separately. The task list in
`status.owner.operations` still describes runner jobs only.

The owner lists active runs and retains the last 64 completed summaries for
`show` and `watch`. A missing or expired ID returns `operation.not_found`. The
summaries contain no process lines.

### Watching a run

Anyone can watch state and step changes. Only root may request `--output`. The
daemon checks the Unix peer UID before subscribing and returns
`permission.denied` on refusal. Output starts at subscription. Use the journal
for earlier lines.

In JSON Lines, an active subscription starts with a `snapshot` event containing
`operation`. Later snapshots report changes. With `--output`, `output` records
carry `stream`, `line` and an optional `truncated` flag for lines cut to a
4096-byte prefix. A `lagged` event counts missed updates or omitted lines in
`skipped`. A slow reader never blocks the operation.

The final envelope contains the terminal run. A watch of a retained completion
returns just that envelope. A successful read exits 0 even for a failed or
cancelled run. Inspect `data.state` for the operation result. Losing the stream
before the result makes the watch fail.

### History and logs

`sudo lmx history` reads completed operations directly from the system journal
across retained boots, including after the daemon stops. The default limit is
20\. Use a positive `--limit N` and an optional kind filter.

| Kind | Filter for history and logs |
| -- | -- |
| `SystemApply` | `apply` |
| `SystemHealth` | `health` |
| `SystemFinalize` | `finalize` |
| `StoreCollect` | `collect` |
| `StoreRoots` | `roots` |

For example, `sudo lmx history apply --limit 5` lists recent applies.
`sudo lmx logs apply --run ID` reads that run's messages across boots. This
text-only command takes either `--run ID` or `--previous`. With neither flag it
shows the latest run of the kind in this boot.

Both commands require access to the system journal. History reports
`permission.denied` for insufficient access and `journal.unavailable` for
journal read errors. Only retained, complete result records appear in history.
Older releases, journal rotation or an abrupt stop can leave no such record.

## Apply

Root only. `apply` reads the requested generation under
`/mnt/limanix/GENERATION/`: `flake/runtime.json`, `environment` and
`environment.sh`. It checks the generation marker, validates the environment
files, reserves store space, runs `nixos-rebuild boot`, then installs the
environment files. After success, the host selects the generation by atomically
replacing the relative symlink `/mnt/limanix/current`; a VM restart boots it.

The operation belongs to `lmxd`: disconnecting does not cancel it. Applying the
same generation joins the running operation; applying another cancels and
replaces it. `apply cancel` waits for the matching operation to stop.

Apply is not atomic across the system profile, boot entries and environment
files. A failed or cancelled build leaves the installed environment unchanged,
but may already have changed the profile and boot entries. After a successful
build, environment installation completes even if cancellation arrives; an
installation failure is reported as `apply.environment_failed`. Reapplying the
generation repairs the profile, boot entries and environment.

With `--follow --json`, stdout is JSON Lines: events first, the final response
last. A follower joining a running operation receives subsequent events and the
outcome. Success returns `state: restart_required`.

| Event | Fields |
| -- | -- |
| `phase` | `phase`: `reserve`, `build`, `environment` |
| `output` | `stream`: `stdout` or `stderr`; `line`; optional `truncated: true` |
| `warning` | `code`, `message`; the operation continues |
| `lagged` | `skipped`: number of missed events or omitted lines |

For lines up to 64 KiB (excluding the newline), `lmxd` checks the entire line
for disk space errors. It forwards the first 4096 bytes on the original stream
and sets `truncated` if it cut the line short.

Longer lines are discarded entirely, including any disk space errors they
contain. When the build returns an exit status, `lmxd` reports the number of
discarded lines in a `lagged` event. A follower can also receive `lagged` when
it falls behind.

## Store reserve

Root only. Collects unreferenced Nix store paths when free space is below the
platform's collection threshold, and waits for completion. Calls share an
existing collection; disconnecting does not stop it. `disk.low` means space is
still below the platform minimum afterwards; the host treats it as a warning
because the update may still succeed.

## Exit status

| Status | Meaning |
| -- | -- |
| `0` | Success |
| `1` | Operation failed or diagnostic checks found a failure; read the JSON response |
| `2` | Usage error |
| `3` | `lmxd` unavailable for `op`, `apply`, `apply cancel`, `store reserve` or `status --wait` |
| `130` | Apply cancelled (`apply.cancelled`) |

## Change the host contract

- Optional fields, new commands, error codes, events, condition types and
  operation kinds are compatible additions. Readers ignore unknown fields,
  events, condition types and operation kinds; an unknown error code is a
  generic failure whose message can be displayed.
- Renaming, removing or changing a field's meaning requires a new contract
  version. New apply phases or states also require a version change.
- Keep each version's examples in `contract/v<version>/` and update its tests.
  Rust tests decode and re-encode the examples without loss; the client tests
  its decoders against the release it pins.

Follow the [contribution guide](https://docs.limanix.dev/contributing/) for
cross-repository changes and release order.
