# Working rules for this repository

- **Ask the owner for an explicit ok before publishing anything on GitHub**
  (push to `main`, tags, releases, images). Pushes to feature branches for CI
  runs follow the same rule unless the owner already approved them.
- Never run `scripts/docker-contract.sh` or `e2e/setup.sh` on the NAS; they are
  for disposable CI runners or VMs only.
- No automatic updates: do not reintroduce an automatic policy or `AUTO`.
- Code, comments and docs in English; Telegram messages in Italian.
- Versions `1.x.y` with a CHANGELOG entry; no release-candidate suffixes.
- Secrets never in the repository: placeholders only.
