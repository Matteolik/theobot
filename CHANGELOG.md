# Changelog

All notable changes to TheoBot. Versions follow `1.x.y`; numbered images on
GHCR are never overwritten.

## 1.0.0 — Unreleased

First Rust version, replacing the Python `nas-bot` of TheoNAS. Not published
as a release yet; running on TheoNAS from the test image `:main`. Review findings are in `docs/review.md`,
verification results in `VALIDATION.md`.

### Behaviour
- Commands `/status`, `/app`, `/aggiorna [progetto]`, `/storico`, `/help`
  (also plain words: `stato`, `app`, …); `/controlla` stays removed.
- **No automatic updates**: a Diun event only sends a message with Aggiorna /
  Ignora; every update starts from an owner action. Setting `AUTO` stops
  startup with an explicit error. Double confirmation for adguard, nginx,
  tailscale. A failed update is restored automatically.
- Aggiorna/Ignora buttons on Diun alerts stay valid for 7 days
  (`NOTICE_TTL_HOURS`, default 168); the second confirmation for adguard,
  nginx, tailscale keeps the short window (`CONFIRM_TTL_SECONDS`, 600). An
  expired button now points to `/aggiorna`.
- Faster: stability is judged from the time each container has been running,
  so projects already up no longer wait 30 s before a pull (an up-to-date
  project answers at once instead of after 33 s); containers are inspected in
  parallel, and button presses and replies no longer wait for the next poll.
- TheoBot reads its own container ID from Docker's mounts instead of the
  hostname, which can keep the ID of a removed container after a recreation;
  every update was refused with "Cannot prove TheoBot identity".
- A job stopped before recreation reports the full cause in Telegram
  ("nessun container toccato" + reason); warnings in the log print the whole
  error chain instead of the outer message only.
- Protected: uptime-kuma, diun, theobot, the bot's own project and the
  container names `Theo-Bot` (final) and `nas-bot` (Python bot during the
  migration), case-insensitive. TheoBot identifies itself by container ID.
- Own UGOS Project `theo-bot` with Diun, separate from Uptime Kuma; data in
  `/volume3/docker/theo-bot/data`; Kuma read at `http://uptime-kuma:3001` by
  joining Kuma's network `uptime-kuma_default` (its port is not published);
  Diun webhook `http://Theo-Bot:8080/diun` with a Bearer secret.
- Used keyboards disappear after a press; outcome arrives as a new message.
- `/status` shows free space as "X GB liberi (Y% usato)" as before; when Kuma
  cannot be read, the reason is logged.

### Reliability and data safety
- Durable SQLite queue with migrations, state machine, persistent Diun inbox,
  one-time confirmations, Telegram offset and outbox checkpoints.
- Updates are sequential, verified within 180 s and restored on failure.
  Rollback re-points the original tag at the retained image (as the Python
  bot): Compose files untouched, Diun keeps watching, UGOS keeps the restored
  version.
- Persistent mounts (named and anonymous volumes, binds) must keep their
  identity after every recreation.
- Recovery after a crash mid-`docker compose up`, including the stopped
  `<id>_<name>` leftover that blocks later `up` with `container_name`.
- Free-space gate (`MIN_FREE_GIB`, default 5, 0 disables) on the volume holding
  Docker's storage, measured through the read-only NAS view; rollbacks are
  never blocked by it.

### Security
- Single container, no installs at startup, read-only root, all capabilities
  dropped; the webhook is never published. Logs never contain the bot token
  (request URLs are stripped) and keep only a bounded stderr tail.
- Minimal Telegram Bot API client on reqwest (no teloxide); rusqlite 0.44
  (fixes RUSTSEC-2026-0459); jiff instead of the unmaintained chrono.

### Build, CI and distribution
- Rust 1.100.1 pinned, Alpine multi-stage image on `docker:28-cli` (Docker CLI
  and Compose plugin), MIT license.
- CI: fmt, Clippy, tests, RustSec audit; image build and smoke test; Docker
  storage moved to `/volume3/@docker` as on TheoNAS; Docker contract and the
  `e2e/` scenarios against the built image.
- Releases publish `:1.x.y` (immutable) and move `:weekly`; a weekly rebuild
  refreshes only `:weekly`.
