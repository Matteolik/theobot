# Validation record — 1.0.0 (unreleased)

Legend: **executed** = run here and passed; **not executed** = still required.
Nothing was run on the NAS, on GitHub or with real Telegram credentials.

## Environment

Linux x86_64 (glibc), Rust **1.97.0** (the pinned 1.100.1 toolchain could not be
downloaded in this environment: the code compiles with 1.97, CI must confirm 1.100.1),
Docker Engine **29.10.1** with the containerd image store (overlayfs), Docker
Compose v5.8.1, Docker storage placed at `/volume3/@docker` to mirror TheoNAS.
No Docker Hub access: fixture images were built offline from a static busybox,
pushed to a minimal local registry (`e2e/registry.py`).

## Executed

| Check | Result |
| --- | --- |
| `cargo fmt --all -- --check` | passed |
| `cargo clippy --locked --all-targets -- -D warnings` | passed (Rust 1.97) |
| `cargo test --locked --all-targets` | 35 passed, 0 failed, 1 ignored (the Docker contract, run separately below) |
| Docker contract (`scripts/docker-contract.sh`, offline variant) on Docker 29.10.1 | passed: snapshot, retain, pull, apply, verify, manual rollback, Diun resolution after rollback, second update, pin cleanup; named volume, anonymous image volume, NAS bind and `/etc/localtime:ro` preserved |
| End-to-end (`e2e/`): real `Theo-Bot` container in its own `theo-bot` project with production mounts, read-only root, `cap_drop: ALL`; webhooks from a `diun` container by name; legacy `nas-bot` in `uptime-kuma`; fake Telegram/Kuma via `host.docker.internal` | 22/22 checks passed (list in `e2e/README.md`), including no automatic update and `docker kill` during `applying` with restoration on restart |
| `cargo audit` | no vulnerabilities; 1 warning: `chrono` unmaintained, listed in Cargo.lock only as an optional dependency of `serde_with` (via bollard) and not compiled |
| Example Compose (`docker compose config --quiet`), workflow/Compose/Diun YAML parsing, `bash -n` of scripts | passed |
| Release binary size (glibc, stripped) | ≈10.5 MB |
| Memory of the running bot (e2e container, glibc build, idle after the scenarios) | ≈10.6 MB RSS for `theobot`; container cgroup ≈2 MiB reported by `docker stats` |

The first Rust draft, as received, was also run first on the same engine: its Docker contract
failed until the fixture was corrected (see docs/review.md), then passed.

## Prepared in CI, not yet executed (repository not created)

The `container` job builds the Alpine image with Rust 1.100.1 and `docker:28-cli`,
smoke-tests it, moves the runner's Docker storage to `/volume3/@docker` and runs
the Docker contract and all `e2e/` scenarios against that image.

## Not executed (required before 1.0.0)

- Alpine/musl image build from the Dockerfile with Rust 1.100.1 and
  `docker:28-cli`; `--version` and `docker compose version` smoke test in it
  (CI job "Docker CLI, Compose and Alpine binary smoke test").
- Docker contract on the GitHub runner (CI job).
- Read-only checks on the NAS (no change to anything):
  `docker info --format '{{.DockerRootDir}} {{.Driver}} {{.ServerVersion}}'`,
  `docker compose version`, and the Compose labels of each project
  (`docker inspect -f '{{index .Config.Labels "com.docker.compose.project.working_dir"}} {{index .Config.Labels "com.docker.compose.project.config_files"}}' <container>`).
- Observation mode on the NAS with a separate test bot.
- Real Telegram API (the fake implements the same JSON methods), real Diun
  payloads, real Uptime Kuma status page.
- Private registry authentication (`DOCKER_CONFIG`), long-running stability,
  musl memory figures.
