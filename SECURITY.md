# Security model

TheoBot is intended for a trusted home NAS administrator. Docker socket access
is equivalent to powerful host control: a read-only mount of the socket does
not limit Docker API operations. The container drops capabilities, uses a
read-only root filesystem and does not publish HTTP ports, but these measures
do not neutralize the privilege of the Docker daemon.

Keep Telegram and Diun credentials private. Use an isolated private chat and
unique webhook secret, deliver it on a trusted isolated network, and rotate both
if exposed. A token file can be used instead of the corresponding environment
variable. Logs never contain request URLs (they embed the bot token) and
include at most the last 600 characters of a failed Docker/Compose command's
stderr, which is needed to diagnose it; do not enable verbose dependency
traces on production. The process sets umask 077 for new private files and refuses symlinked database
and lock files. The SQLite database includes operation metadata and capabilities:
restrict access to it.

Compose project definitions are trusted administrator-controlled code, not
untrusted inputs. TheoBot rejects unverified paths, protects its own identity,
and invokes Docker using argument arrays and a restricted environment.
A compromised Docker daemon or compromised host administrator is outside the
security boundary.

Before publishing, review dependencies and the included lockfile, pin
base/action digests as appropriate, verify the release policy on GHCR, and review
the MIT license (confirmed by the owner on 2026-12-15).

TheoBot attests its own container (name `Theo-Bot`, or `nas-bot` during the
migration) against the container ID in the kernel's mount table
and confirms its bind sources and destinations. It does not mount
Docker's storage directory: free space is measured through the read-only NAS
volume view. Persistent mount identities (named and anonymous volumes, binds)
must be unchanged after every recreation. These checks do not protect against a malicious host
administrator, application-level schema migrations, or all host-side races.
