# Embed Roka in a Linux application

Use `roka-builder` to make an image and `roka-oci` to control an existing local supervisor. The [example](../examples/embedded.rs) builds from scratch, imports an image by digest, starts a recorded job, waits for its exit, reads stdout and removes the stopped task. It needs no registry access.

## Run the example

Set up the [Linux runtime](../systemd/README.md#install) and install a statically linked BusyBox for the host architecture. Ubuntu provides `busybox-static`. Run the following command from the repository root as the user who owns the supervisor.

```sh
cargo run --locked --example embedded -- \
  "$XDG_RUNTIME_DIR/roka-oci/control.sock" \
  "$HOME/.local/share/roka-runtime" \
  "$HOME/.cache/roka/embedded-builder" \
  "$(command -v busybox)"
```

The program checks that the job exits successfully and prints `hello from Roka`. It leaves the image and builder cache available for reuse. To run it in a separate crate, copy the example into `src/main.rs`, use matching versions of `roka-builder` and `roka-oci`, and enable Tokio's `rt`, `macros` and `io-util` features.

## Select a supervisor

Pass the absolute socket path and matching data directory to `roka_oci::client::Instance::connect`. The socket carries control requests. The client reads task output from the data directory's `logs/` subdirectory. The caller is responsible for pairing these paths. Both processes must have access to the same files and run as the same user.

You can keep several clients in one process. Each request uses its instance's socket, and each builder can choose a cache with `ImageBuilder::store`. Connecting checks the runtime backend and protocol. Call `runtime_info()` again after an upgrade to check compatibility or inspect the list of quarantined tasks.

All clients of a supervisor share its grants and task inventory. Use separate service accounts across trust boundaries. The application owns any installation or lifecycle management of the supervisor.

## Handle completion and failures

- Keep the temporary directory returned by `runtime_layout()` alive and unchanged until `import_layout` completes. Pass both the manifest digest and the image config ID. Use the returned immutable image ID in `Service::new`.
- `run` returns an exact task ID after startup and retains the task until removal. `launch` exposes the additional `LaunchResult::MissingTag` result and the auto-removal option.
- `wait_status` returns `ExitStatus::Code(u8)` or `ExitStatus::Unknown`. Unknown means the task finished but its exit code could not be recovered. The integer `wait` method reports this as `-1`. An error while observing the task leaves its completion uncertain.
- Both wait methods allow up to a minute for recovery after a disconnect and have no overall deadline. Wrap them in `tokio::time::timeout` for an application deadline. Dropping the wait future leaves the task running. Use `stop` to request shutdown.
- Take a log snapshot before removal. `log_stream(id, false, false)` reads up to the most recent 64 KiB of stdout. Set the second argument for stderr or the third to follow new writes. Drop a live follower when finished.
- `remove_stopped` refuses to remove a running task. `remove` forces teardown, including a live process.

Control operations share the CLI's deadlines. The handshake allows five seconds, image imports ten minutes, and stop the requested grace period plus thirty seconds. Other instance control requests allow one minute. Timeouts do not cancel mutations already received by the supervisor.

## Reconcile a lost reply

Match `roka_oci::client::InstanceError` directly. The enum is non-exhaustive, so include a fallback arm.

| Variant | Meaning |
| --- | --- |
| `InvalidInput` | Local input validation failed before transmission. Check paths and log IDs. |
| `Incompatible` | The handshake returned an unsupported backend or protocol. The variant carries the reported `RuntimeInfo`. |
| `Rejected` | The supervisor returned an explicit error. Its message is for diagnostics. |
| `MissingTag` | `run` found no local image for the requested tag. |
| `Unavailable` | The request could not be sent, an observation failed, or logs could not be opened. |
| `OutcomeUnknown` | A mutation was sent and its reply was lost, malformed or late. Check state before retrying. |

Give each launch a unique name and retain the task when its effects matter. After `OutcomeUnknown`, use `instance.ps(true)` to include stopped tasks on the same supervisor. Use `instance.resolve_task(name)` to obtain the current full ID and verify the task with `instance.inspect(&id)` before acting on it. A name may have been reused. A missing task cannot prove the operation never ran, especially with auto-removal. Dropping an in-flight mutation future also requires reconciliation.
