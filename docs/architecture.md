# Operation model

## Durable boundaries

The database uses WAL, foreign keys, synchronous FULL, short transactions,
versioned migrations, and a process-level exclusive lock. Migration 002 adds
the raw Diun inbox and per-message delivery checkpoints (its batch column is unused since automatic updates were removed). The data directory
must be local persistent storage, not a network filesystem. SQLite remains the
source of truth for work.

```text
Diun -> authenticated raw inbox -> validated project -> grouped dispatch -> Telegram message
owner button -> one-time confirmation -> queued job
Telegram -> owner/capability check -> transaction -> queued jobs
                                                |
                                      single sequential worker
                                                |
queued -> preparing -> pulling -> applying -> verifying -> success
                         |           |            |
                      failed         +-- rolling_back --> rolled_back
                                              |
                                      recovery_required
```

The bot captures a baseline only for stable running services and records
previously stopped containers separately. A stopped service is never assumed
to be healthy or intentionally stopped by inference alone. Explicit named
volume identity, bind source device/inode and persistent mount inventory are
recorded before recreation, including anonymous volumes (declared in Compose
or implicitly by an image VOLUME), which Compose reattaches on recreation. Before pulling, it records every
active service's exact image ID, replica count, original image and private pin
in SQLite; then it creates and verifies the pins. After a read-only preflight and before applying, it writes
the expected new IDs and the applying phase. If the pull or preparation fails,
no service is recreated. An interruption after applying begins conservatively
restores the recorded predecessor, even if the update might already be healthy.

The worker confirms the same image IDs, exact active replica counts, unchanged
stopped IDs, healthy Docker state and stable container IDs/restart counters
for the configured period within the 180-second verification budget.
Containers without a health check are assessed only by running state and restart
stability, not application-level readiness. Kuma remains the monitoring owner.

The last successful job's snapshot is retained for manual rollback. The restore
action is tied to that job ID; it cannot select a newer snapshot through an old
button. A manual rollback also has a persistent snapshot and is recoverable.
All critical manual mutation requests require two one-use TTL-limited capabilities.

## Project-scoped restore

Original project YAML is never edited by TheoBot and no override file exists.
Before pulling, each active service's image is retained under a private tag
`theobot-rollback:<job>-<n>`. Restoration re-points the service's original
image reference at that retained image (`docker image tag`), then runs Compose
with the explicit project name, working directory, ordered config files, no
dependencies, no build, `--pull never`, `--force-recreate` and the original
replica counts. This is the Python bot's proven method: the container keeps its
registry reference, so Diun keeps watching it and UGOS recreating the project
keeps the restored version. Digest-pinned references need no tag. If another
project uses the same reference, its running containers are untouched and a
warning is logged; only their next recreation would use the restored image.

Before restoring, a stopped `<old id[:12]>_<name>` container that an
interrupted Compose recreation left next to the original is removed (without
its volumes): with `container_name` it would make every later `up` fail on the
name conflict. Stopped containers of active services do not count as extra
replicas during recovery; running extras still fail closed.

One predecessor per successful project is retained; unreachable old pins are
eligible for selective removal. Pins referenced by any container are not
removed. No pruning, global cleanup, force image deletion, volume removal,
or external command construction through a shell is implemented.
A rollback can still fail if Docker storage is completely exhausted, pins were
removed externally, configuration changed, or Docker itself is unavailable.
The free-space gate is bypassed for rollback, not a guarantee of disk availability.

## Failure and concurrency assumptions

- Only one TheoBot process may use its persistent directory.
- Do not use UGOS, another updater, or a direct Docker command to mutate a managed
  project concurrently with TheoBot. External operations are not covered by its
  lock. Compose input hashes, identities and image checks detect many conflicts,
  but cannot make the Docker daemon transactional.
- If an operation remains in recovery_required, no queued jobs are claimed or obsolete pins cleaned.
  Investigate the issue with the NAS administrator, preserve data/pins, correct
  the cause, and restart in live mode to attempt restoration again. There is no
  automatic override to bypass the queue block.
- Telegram retries are at-least-once. Each sent chunk advances a persistent
  cursor; a crash between send and cursor acknowledgement can duplicate that
  chunk. Capability consumption, queueing and offset checkpoint are atomic.
  Polling and delivery have independent readiness gates. No new update starts
  during an outage, while persisted/restoration jobs can still recover. Owner
  commands in groups or from a different user are ignored.
- Every authenticated Diun update is written to the raw inbox before Docker is
  contacted. Docker errors defer resolution without losing acknowledged events;
  only the minimal mapping metadata is stored. Raw inbox capacity is 4096
  unresolved events, rejecting additional requests with 503 rather than
  acknowledging lost work. Processed deduplication records expire after 90 days;
  unprocessed work and job history do not expire. A Diun event never queues a
  job: it becomes one grouped message per project; recovery-required alerts are
  immediate.
- Each Docker CLI/Compose invocation gets a separate Unix process group. On
  cancellation or timeout, that group is terminated and stdout is bounded.
  A daemon request already accepted cannot be made transactional or canceled
  reliably. Restoration checks membership twice after a short settling period
  and fails closed if still changing. Do not run external concurrent mutations.
- An observation run never mutates Docker, including interrupted jobs. It
  records notifications and refuses confirmations; previously observed
  events are not automatically replayed on switching to live.
- Diun events are deduplicated by project/image/digest/platform.
- A Docker image rollback does not undo incompatible schema migrations,
  changes in volumes, or changes outside the selected project.
