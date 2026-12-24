# Validation record — 1.0.0

Sections are in chronological order. The first two describe the build of
2026-12-15; the last ones cover the field trial and what is still unproven.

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

## GitHub Actions (run 49496038981, commit 8f2e642, 2026-12-15)

| Check | Result |
| --- | --- |
| Toolchain | rustc/cargo 1.100.1 (pinned) |
| fmt, Clippy `-D warnings`, `cargo test --locked` | passed (35 tests, 1 ignored) |
| `cargo audit` (239 crates) | no vulnerabilities; 1 warning: `chrono` unmaintained, lockfile-only optional dependency of `serde_with`, not compiled |
| Alpine image build (`rust:1.100.1-alpine` → `docker:28-cli`, Alpine 3.22.2) | passed; image 80.5 MB; binary linked only to musl |
| In-image tools | Docker CLI 28.5.2, Docker Compose v2.40.3, tzdata Europe/Rome, wget for the healthcheck |
| Startup refusals | without configuration (missing token) and with `AUTO` set: explicit errors |
| Docker contract (runner Docker storage moved to `/volume3/@docker`, overlayfs) | passed |
| `e2e/` against the Alpine image | 22/22 passed, including `docker kill` during `applying` |
| Idle memory after the scenarios | `theobot` 8.2 MB RSS; container cgroup 1.6 MiB |

The first CI run failed only in the e2e harness: the Python test registry did
not answer Docker's HTTPS probe in a way that triggers the plain-HTTP
fallback. Fixed in the harness (`e2e/registry.py`), not in TheoBot.

## Field trial on TheoNAS (2026-12-15 to 2026-12-24, image `:main`)

Reported by the owner, with the real Telegram bot, Diun and Uptime Kuma.

| Check | Result |
| --- | --- |
| `/status` with all Kuma monitors and the three volumes | works |
| Diun alerts delivered with buttons | works |
| Buttons pressed two hours after the alert | failed (expired after 10 minutes); fixed, now valid 7 days |
| Updates from Telegram | all refused with "Cannot prove TheoBot identity" (stale hostname after a recreation); fixed on 2026-12-23 |
| First real update after that fix | completed with success on 2026-12-23 |
| Speed | too slow (30 s observation before every pull); fixed on 2026-12-24 |

## Speed fix (2026-12-24, local Docker 29.10.1, NAS default timings)

| Operation | Before | After |
| --- | --- | --- |
| `/status` | 0.9 s | 0.1 s |
| `/app` | 1.0 s | 0.1 s |
| Project already up to date | 33.0 s | 0.4 s |
| Full update of the fixture | 77.4 s | 41.3 s |

39 unit and integration tests and 22/22 end-to-end scenarios pass, the latter
with a stale container hostname as seen on the NAS. CI must be green on the
release commit before it is tagged.

## Not proven at release time

- The speed fix on the NAS itself.
- Rollback, and a project with double confirmation (adguard, nginx,
  tailscale), on the NAS: covered only by the automated scenarios.
- Private registry authentication (`DOCKER_CONFIG`), long-running stability.
