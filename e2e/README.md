# End-to-end tests (disposable VM or CI runner only)

**Never run on the NAS.** `setup.sh` creates `/volume1..3`, writes Compose
projects under `/volume3/docker`, deletes TheoBot's data directory and
recreates containers. It refuses to run unless `THEOBOT_DISPOSABLE_E2E=1` is
set, no unrelated containers exist, and `/volume3/docker` is either absent or
marked as an e2e sandbox.

What it builds: the NAS layout (`/volume3/docker/<project>`), the `theo-bot`
project with `Theo-Bot` (production mounts, read-only root, all capabilities
dropped, data in `/volume3/docker/theo-bot/data`) and a stand-in `diun` that
sends the webhooks over the project network to `http://Theo-Bot:8080/diun`,
the `uptime-kuma` project with a stand-in `nas-bot` (the Python bot during the
migration), Kuma and Telegram reached through `host.docker.internal`, two target
projects (`homepage`, formerly automatic; `nginx`, double confirmation) whose
image declares an anonymous `VOLUME`, a minimal local registry (`registry.py`)
and a fake Telegram Bot API + Uptime Kuma status page (`fake_telegram.py`).
If Docker's storage is on `/volume3` (as on TheoNAS and in CI) the free-space
gate is active; otherwise it is disabled.

```sh
docker build -t theobot:ci .              # from the repository root
sudo THEOBOT_DISPOSABLE_E2E=1 e2e/setup.sh
sudo python3 -I e2e/e2e.py                # all scenarios
```

`THEOBOT_E2E_IMAGE` selects the bot image (default `theobot:ci`) and
`THEOBOT_E2E_BASE` the fixture base image (default `alpine:3.22`). Run
`setup.sh` again before each full run. CI runs it on every push.

Scenarios (`e2e.py`): commands (`/status`, plain `app`, `/controlla` ignored),
webhook authentication, Diun event that does **not** update anything by itself,
update after the owner's button with preserved bind/anonymous-volume data,
rollback from the result button with the original image reference kept (Diun
continuity) and the keyboard removed, double confirmation for a critical
project, `Theo-Bot`, `diun` and `nas-bot` notification-only and their projects
never offered for update, and `docker kill` of the bot during `applying`
followed by restoration on restart.
