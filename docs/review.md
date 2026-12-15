# First review of the Rust draft

The original source candidate was not compiler-checked. This review used an
actual Linux Rust toolchain, the full dependency graph, tests, Clippy, and an
official checksum-verified standalone Compose binary for offline configuration
compatibility. No production service or Docker daemon was accessed.

| Severity | Finding | Response |
| --- | --- | --- |
| Blocking | Two image-tag/remove calls passed integer timeouts where Duration was required. | Corrected and compiler-checked. |
| Blocking | Compose v2 requires a value for config --hash, although newer versions may expose a flag. | Try --hash=* first and the flag form only as a read-only fallback; deployed hashes must still match. |
| Critical | Image-only rollback did not preserve/verify persistent mount identity; anonymous volumes can be recreated without their data. | Explicit named volumes and verified binds only; snapshot mount/source identity, prevent unmanaged new image VOLUMEs, refuse changed storage. |
| Critical | A timed-out Compose CLI could leave its plugin/descendants running. | Separate process group, cancellation/timeout termination, bounded output, membership settling check. |
| High | Recovery could not recreate a last missing active container even with known configuration. | Permit missing active containers only with attested persistence and unchanged project metadata; require all stopped containers to remain. |
| High | Self identification relied on merely finding the configured name. | Verify actual default container hostname against the inspected container ID; attest same-path project/data and volume mounts. |
| High | DockerRootDir alone can be misleading for a separate image store or nested mount. | Require classic known storage driver, verify explicit root bind, check layer/data/temp filesystems; otherwise fail closed. |
| High | A webhook resolved Docker identity before persisting, causing transient Docker faults to jeopardize a notification. | Migration 002 stores minimal authenticated event before Docker I/O, retries resolution durably, and transactionally moves it into the grouped inbox. |
| High | Polling/delivery outage did not suspend new mutations. | Independent readiness signals gate new updates, never recovery or already queued rollback. |
| High | Job transitions were validated only against caller-supplied allowed states. | Explicit transition and completion invariants in SQLite repository; validated snapshot/expected-image barrier. |
| Medium | Automatic results arrived separately, losing the original batched-summary behavior. | Persist automatic job batch ID and send one completion digest, with urgent failure notice immediate. |
| Medium | Failed later Telegram chunks caused all earlier chunks to be retried. | Persist next-chunk cursor; unavoidable send/ack crash window remains at-least-once. |
| Medium | A valid owner could not request rollback of the currently unhealthy but running service. | Manual rollback accepts degraded running/restarting containers, verifies configuration and exact storage; stopped/paused state is not overridden. |
| Medium | Normalized Compose JSON can omit false create_host_path in a bind object. | Recognize the canonical empty bind object as false; reject short-syntax true for unverifiable host paths. |
| Medium | Initial build used floating compiler and absent lockfile. | Tested toolchain pin, genuine Cargo.lock, strict format/Clippy/test workflows. |

## Residual limitations and review decisions

- No Docker daemon or NAS was available. Offline Compose configuration checks
  are not a Docker engine integration test. The complete contract, Dockerfile
  build, actual Alpine compatibility and UGOS project labels remain gates.
- Rollback restores container images and verifies persistent mount identity.
  It cannot revert data/schema changes, and unchanged mount identity is not a
  backup. Require independent backups and backward-compatible auto-updates.
- Docker cannot provide an atomic transaction spanning Compose actions. A
  daemon operation may have already been accepted before CLI cancellation,
  hence the settling check and fail-closed recovery. External concurrent
  UGOS/Desktop/CLI updates remain unsupported.
- Diun cannot watch a private local rollback pin as if it were the original
  upstream tag. The rollback override disables that Docker-provider entry;
  configure an appropriate file-provider entry or perform the next update
  manually. No protected Diun project is edited automatically.
- Docker 29's separate containerd image-store filesystem is intentionally
  unsupported until the actual NAS layout is attested.
- A compiler future-incompatibility warning remains in the upstream
  proc-macro-error2 dependency via Teloxide/aquamarine. It did not prevent
  compilation or tests on the pinned compiler. No claim is made that the
  dependency set is free from vulnerabilities; run an advisory audit before
  release.
- The choice of an MIT license, two Tokio worker threads, stricter 5 GiB
  threshold, and the outage-based update gate are proposed defaults to review
  before publishing.

# Second review (against the Python bot and a real Docker engine)

Method: full source review against the original Python bot, then execution on
a real Docker Engine 29.10.1 (containerd image store, overlayfs) with an offline
registry, a NAS-like `/volume1..3` layout and a fake Telegram Bot API. Each
finding below was reproduced or proven by a test unless marked "by inspection".

| Severity | Finding | Response |
| --- | --- | --- |
| Blocker | `space_check` accepted only overlay2/vfs/fuse-overlayfs/aufs and refused the containerd snapshotter: on Docker 29 (default store) no update could ever start. By inspection, confirmed with the local daemon's `docker info`. | Measure free space of the volume holding `DockerRootDir` through the read-only NAS view; any driver. |
| Blocker | Updates required UGOS-deployed `config-hash` labels to equal hashes computed by the bot's own Compose; hashes change between Compose versions. By inspection. | Gate removed; config stability between snapshot and apply is still enforced with the bot's own resolved-config hash. |
| Critical | Anonymous/implicit image volumes and short-syntax host binds were refused: updates of common images (`VOLUME /config`, `/etc/localtime:ro`) would always fail. | Supported; identities verified after recreation (contract + e2e tests). |
| Critical | Crash during `compose up` left a stopped `<id>_<name>` container; with `container_name` every restore failed on the name conflict → service down, queue blocked. Reproduced with `docker kill`. | Leftover removed before restore; recovery verified end to end. |
| High | Rollback via private tag + override disabled Diun for the project (`diun.enable=false`) until manual file-provider setup; config_files labels pointed into the bot's data dir. | Python-style retag rollback; Diun resolution after rollback tested. |
| High | Readiness required `getChat`; a parse/permission failure stopped every new update silently. Reproduced with the fake API. | Probe removed; polling and delivery gates remain. |
| High | The bot mounted Docker's whole storage directory read-only (container filesystems, layers, volumes). | Not needed any more; removed. |
| High | stderr of Docker/Compose was discarded: failures showed only an exit code (the "No such image" root cause below was invisible). | Bounded stderr tail in errors and logs. |
| Medium | Contract fixture rebuilt the tag before the snapshot; under the containerd store this deletes the running old image, so the earlier contract could not pass there; it also leaked its named volume. | Fixture publishes without moving the local tag; `down -v`. |
| Medium | Automatic run sent "in coda" plus a result; noop runs sent messages; used buttons stayed visible; plain-word commands lost. | Python behaviour restored. |
| Medium | `libsqlite3-sys` 0.30 bundled a vulnerable SQLite (RUSTSEC-2026-0459); `chrono` and `proc-macro-error2` unmaintained. | rusqlite 0.44, jiff, teloxide removed. |
| Low | Release workflow left `:weekly` behind a new release for up to a week. | Release moves `:weekly`. |

## Open points (not changed, for the owner to decide)

- A project whose current containers are unhealthy cannot be updated (the
  baseline must be stable), even manually; an update that would fix a broken
  app is refused. Proposal: allow it for manual/confirmed updates only.
- bollard 0.18 (API 1.47 stubs) works with Docker 29 through version
  negotiation; newer bollard has a different options API. Low priority.
- The image build (Rust 1.100.1 on Alpine/musl, `docker:28-cli`) could not run
  here (no access to Docker Hub or the 1.100.1 toolchain); CI must prove it.
- Whether UGOS projects carry correct `working_dir`/`config_files` labels and
  whether `cap_drop: [ALL]` can read UGOS ACL-protected folders must be checked
  on the NAS with read-only commands before any live run.
