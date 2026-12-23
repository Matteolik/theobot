#!/usr/bin/env bash
# End-to-end environment on a DISPOSABLE Linux VM with Docker. It creates
# /volume1..3 and Compose projects under /volume3/docker, deletes TheoBot's data
# directory and recreates containers. NEVER run it on the NAS.
set -euo pipefail
[[ "${THEOBOT_DISPOSABLE_E2E:-}" == "1" ]] || { echo "Refusing: set THEOBOT_DISPOSABLE_E2E=1 on a disposable VM" >&2; exit 1; }
[[ -e /etc/ugreen-release || -d /ugreen || -d /volume1/@appstore ]] && { echo "Refusing: this looks like a NAS" >&2; exit 1; }
if [[ -d /volume3/docker ]] && [[ ! -f /volume3/.theobot-e2e-sandbox ]]; then
  echo "Refusing: /volume3/docker exists and is not an e2e sandbox" >&2; exit 1
fi
others="$(docker ps -a --format '{{.Names}}' | grep -vxE 'Theo-Bot|diun|nas-bot|homepage|nginx-app' || true)"
[[ -z "$others" ]] || { echo "Refusing: unrelated containers exist: $others" >&2; exit 1; }

here="$(cd "$(dirname "$0")" && pwd)"
# The free-space gate needs Docker storage on a NAS volume; elsewhere disable it.
MIN_FREE=1
[[ "$(docker info --format '{{.DockerRootDir}}')" == /volume[123]/* ]] || MIN_FREE=0
IMAGE="${THEOBOT_E2E_IMAGE:-theobot:ci}"
BASE="${THEOBOT_E2E_BASE:-alpine:3.22}"
mkdir -p /volume1 /volume2 /volume3/docker && touch /volume3/.theobot-e2e-sandbox
mkdir -p /volume3/docker/uptime-kuma /volume3/docker/theo-bot/data /volume3/docker/homepage/config /volume3/docker/nginx
work="$(mktemp -d)"; trap 'rm -rf "$work"' EXIT
cat > "$work/Dockerfile" <<DOCKER
FROM $BASE
ARG RELEASE
RUN printf '%s' "\$RELEASE" > /version && touch /ready
VOLUME /cache
HEALTHCHECK --interval=2s --timeout=2s --retries=3 CMD test -f /ready
CMD ["sleep","100000"]
DOCKER
cat > /volume3/docker/homepage/docker-compose.yaml <<'YAML'
services:
  homepage:
    image: 127.0.0.1:5000/homepage:latest
    container_name: homepage
    restart: unless-stopped
    volumes:
      - /volume3/docker/homepage/config:/app/config
      - /etc/localtime:/etc/localtime:ro
YAML
cat > /volume3/docker/nginx/docker-compose.yaml <<'YAML'
services:
  app:
    image: 127.0.0.1:5000/nginx:latest
    container_name: nginx-app
    restart: unless-stopped
    volumes:
      - data:/data
volumes:
  data:
YAML
# The Python bot stays in the uptime-kuma project during the migration (stand-in).
cat > /volume3/docker/uptime-kuma/docker-compose.yaml <<YAML
services:
  nas-bot:
    image: $BASE
    container_name: nas-bot
    command: ["sleep", "infinity"]
YAML
# TheoBot's own project, separate from Kuma, with Diun (stand-in) beside it.
cat > /volume3/docker/theo-bot/docker-compose.yaml <<YAML
services:
  theo-bot:
    image: $IMAGE
    container_name: Theo-Bot
    # Stale short ID, as left by a UGOS recreation (seen on TheoNAS, 23/12/2026).
    hostname: 0123456789ab
    restart: unless-stopped
    init: true
    environment:
      THEOBOT_MODE: live
      TELEGRAM_TOKEN: "123456:e2e-placeholder-token"
      TELEGRAM_CHAT_ID: "424242"
      DIUN_WEBHOOK_SECRET: e2e-webhook-secret-0123456789abcdef
      TELEGRAM_API_URL: http://host.docker.internal:8081
      KUMA_URL: http://host.docker.internal:8081
      STABLE_SECONDS: "5"
      VERIFY_TIMEOUT_SECONDS: "60"
      DIUN_GROUP_SECONDS: "5"
      MIN_FREE_GIB: "$MIN_FREE"
    extra_hosts: ["host.docker.internal:host-gateway"]
    read_only: true
    cap_drop: [ALL]
    security_opt: ["no-new-privileges:true"]
    tmpfs: ["/tmp:mode=1777,size=64m"]
    volumes:
      - /var/run/docker.sock:/var/run/docker.sock:ro
      - /volume3/docker:/volume3/docker:ro
      - /volume3/docker/theo-bot/data:/volume3/docker/theo-bot/data
      - /volume1:/vol1:ro
      - /volume2:/vol2:ro
      - /volume3:/vol3:ro
  diun:
    image: $BASE
    container_name: diun
    command: ["sleep", "infinity"]
YAML

for p in uptime-kuma theo-bot; do docker compose -p $p -f /volume3/docker/$p/docker-compose.yaml down >/dev/null 2>&1 || true; done
for app in homepage nginx; do docker compose -p $app -f /volume3/docker/$app/docker-compose.yaml down -v >/dev/null 2>&1 || true; done
docker images --format '{{.Repository}}:{{.Tag}}' | grep -E '^127.0.0.1:5000/|^theobot-rollback:|^tmp/' | xargs -r docker rmi -f >/dev/null 2>&1 || true
rm -rf /volume3/docker/theo-bot/data/* /volume3/docker/homepage/config/*
pkill -f "$here/registry.py" || true; pkill -f "$here/fake_telegram.py" || true; sleep 0.5
(python3 -I "$here/registry.py" 5000 >/tmp/e2e-registry.log 2>&1 &)
(python3 -I "$here/fake_telegram.py" 8081 424242 >/tmp/e2e-telegram.log 2>&1 &)
sleep 1
for app in homepage nginx; do
  docker build -q --build-arg RELEASE=v1 -t 127.0.0.1:5000/$app:latest "$work" >/dev/null
  docker push -q 127.0.0.1:5000/$app:latest >/dev/null
  (cd /volume3/docker/$app && docker compose -p $app up -d --wait >/dev/null 2>&1)
done
docker exec homepage sh -c 'echo cache-sentinel > /cache/s && echo cfg > /app/config/s'
docker exec nginx-app sh -c 'echo data-sentinel > /data/s'
# Publish v2 without moving the local tag (see scripts/docker-contract.sh).
for app in homepage nginx; do
  docker build -q --build-arg RELEASE=v2 -t tmp/$app:v2 "$work" >/dev/null
  old=$(docker image inspect -f '{{.Id}}' 127.0.0.1:5000/$app:latest)
  docker tag tmp/$app:v2 127.0.0.1:5000/$app:latest
  docker push -q 127.0.0.1:5000/$app:latest >/dev/null
  docker tag "$old" 127.0.0.1:5000/$app:latest
  docker rmi tmp/$app:v2 >/dev/null
done
for p in uptime-kuma theo-bot; do (cd /volume3/docker/$p && docker compose -p $p up -d >/dev/null 2>&1); done
sleep 5
docker ps --format '{{.Names}} {{.Status}}'
