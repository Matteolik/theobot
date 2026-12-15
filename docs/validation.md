# Verification checklist

## Current checks

- Source reviewed against the Python bot; unit tests, Docker contract and
  the `e2e/` scenarios executed on Docker 29.10.1 (see VALIDATION.md).
- Alpine image build with the pinned toolchain, hosted CI and NAS behaviour
  remain **unverified**.

## Required hosted CI gates

1. Review/commit the included lockfile and Rust toolchain pin; run a dependency advisory audit.
2. Run cargo test, cargo clippy and build the Alpine image.
3. Smoke-test binary launch and the official Docker Compose plugin.
4. Execute the disposable CI Docker contract: protect self project, capture and
   pin old image, publish a newer local registry image, update running service
   without starting stopped service, restore the previous image by re-pointing
   the original tag, verify named/anonymous volume sentinels, resolve a Diun
   event for the restored container, update again and clean pins.
5. Review the security model and ensure no workflow can overwrite numbered images.

## Required separate test NAS/staging acceptance

Use dedicated test token, secret, project names, database and volumes.
Do not reuse production Telegram token or production bot data directory.

| Scenario | Expected result |
| --- | --- |
| Observe mode | No Docker mutation, no queued jobs |
| Diun event in live mode | Message with Aggiorna/Ignora only, never a job |
| AUTO set | Startup refused |
| Theo-Bot and a legacy nas-bot side by side | TheoBot identifies itself by container ID; both projects/identities protected |
| Invalid/missing webhook secret, over 64 KiB | Rejected |
| Duplicate webhook; multiple events for a project | Deduplicated and grouped |
| Docker unavailable at webhook receipt | Acknowledged event survives restart and resolves later |
| Telegram delivery/polling outage | New updates wait; necessary restoration not gated |
| Anonymous or implicit volume | Same volume reattached after update and rollback |
| Changed bind/named volume identity | Update or restoration fails closed |
| Telegram command from wrong owner | Ignored |
| Protected project renamed or identity unavailable | No updates |
| Critical confirmation canceled, expired, repeated | No unauthorized job |
| Docker storage not on a NAS volume or insufficient space | Update blocked before recreation (MIN_FREE_GIB=0 disables) |
| Compose files edited after deployment | Applied by the next update (as UGOS) |
| Pull fails; healthy baseline absent | No running container recreation |
| No updated image | No recreation |
| Healthy update | Exact images and stable state verified; predecessor retained |
| New container unhealthy or restarting | Restore scoped predecessor |
| Intentionally stopped service | Stays stopped and unchanged |
| Shared image tag | Tag re-pointed; other projects keep running containers; warning logged |
| Force restart before/after each state barrier | Recovery is deterministic, no concurrent job |
| Rollback failure or missing pin | Queue remains suspended |
| Manual rollback under low disk | Attempted without minimum-space policy gate |
| Restart after Telegram action | Nonce cannot be reused |
| Uptime Kuma unavailable | Explicit unknown status |
| Registry credentials private | Pull works without logging secrets |
| UGOS labels | working_dir/config_files point to /volume3/docker/<project> |
| Diun after restore | Same image reference, next newer image reported |
| Bot killed during compose up | Leftover removed, predecessor restored |

Do not create a release tag, replace the original bot, set production live mode,
or give a production token to TheoBot before acceptance.
