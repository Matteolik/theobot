#!/usr/bin/env bash
# Run only on an isolated, disposable GitHub-hosted Docker runner.
set -euo pipefail
[[ "${CI:-}" == "true" && "${THEOBOT_DISPOSABLE_DOCKER_TEST:-}" == "1" ]] || {
  echo "Refusing: disposable CI runner required" >&2; exit 1;
}
for name in Theo-Bot theobot-test-registry; do
  if docker container inspect "$name" >/dev/null 2>&1; then
    echo "Refusing: container $name already exists" >&2; exit 1
  fi
done
if [[ -n "$(docker ps -aq --filter label=com.docker.compose.project=theobot-test-target)" ]]; then
  echo "Refusing: fixture project already exists" >&2; exit 1
fi
root="$(mktemp -d)"
export THEOBOT_FIXTURE_ROOT="$root"
mkdir -p "$root/self" "$root/target" "$root/data" "$root/target/persist"
if docker volume inspect theobot-test-storage >/dev/null 2>&1; then echo "Refusing: fixture volume already exists" >&2; exit 1; fi
image="127.0.0.1:5000/theobot-fixture:mutable"
cleanup() {
  docker compose -p theobot-test-target -f "$root/target/compose.yaml" down -v >/dev/null 2>&1 || true
  docker compose -p theobot-test-self -f "$root/self/compose.yaml" down >/dev/null 2>&1 || true
  docker rm -f theobot-test-registry >/dev/null 2>&1 || true
  rm -rf "$root"
}
trap cleanup EXIT
cat > "$root/self/compose.yaml" <<YAML
services:
  bot:
    image: alpine:3.22
    container_name: Theo-Bot
    command: ["sleep", "600"]
    volumes:
      - "$root:$root:ro"
      - "$root/data:$root/data:rw"
YAML
cat > "$root/target/compose.yaml" <<YAML
services:
  web:
    image: $image
    command: ["sleep", "600"]
    volumes:
      - data:/data
      - /etc/localtime:/etc/localtime:ro
      - type: bind
        source: "$root/target/persist"
        target: /persist
        bind: {create_host_path: false}
    healthcheck:
      test: ["CMD", "test", "-f", "/etc/theobot-ready"]
      interval: 1s
      timeout: 1s
      retries: 5
  optional:
    image: alpine:3.22
    command: ["sleep", "600"]
volumes:
  data:
    name: theobot-test-storage
YAML
cat > "$root/Dockerfile" <<'DOCKER'
FROM alpine:3.22
ARG RELEASE
RUN touch /etc/theobot-ready && printf '%s' "$RELEASE" >/etc/theobot-version
# Implicit anonymous volume, as many real images declare (e.g. VOLUME /config).
VOLUME /cache
DOCKER
docker run -d --name theobot-test-registry -p 127.0.0.1:5000:5000 registry:2
for i in {1..30}; do curl -fsS http://127.0.0.1:5000/v2/ >/dev/null && break; sleep 1; done
docker build --build-arg RELEASE=old -t "$image" "$root"
docker push "$image"
docker compose -p theobot-test-self -f "$root/self/compose.yaml" up -d
docker compose -p theobot-test-target -f "$root/target/compose.yaml" up -d --wait --wait-timeout 60
docker compose -p theobot-test-target -f "$root/target/compose.yaml" stop optional
docker compose -p theobot-test-target -f "$root/target/compose.yaml" exec -T web sh -c 'printf fixture-data >/data/sentinel && printf cache-data >/cache/sentinel'
# Publish the new release without moving the local tag first: with the
# containerd image store, rebuilding a tag can delete the image still used by
# a running container. In production the old image is pinned before any pull.
old_id="$(docker image inspect --format '{{.Id}}' "$image")"
docker build --build-arg RELEASE=new -t "${image%:*}:next" "$root"
docker tag "${image%:*}:next" "$image"
docker push "$image"
docker tag "$old_id" "$image"
docker rmi "${image%:*}:next" >/dev/null
cargo test --locked --test docker_contract -- --ignored --nocapture
