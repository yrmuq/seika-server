#!/usr/bin/env bash
set -euo pipefail

cargo test --locked
bash packaging/image/database.sh

export SEIKA_DOMAIN=example.invalid LIVEKIT_API_KEY=devkey
for variable in SEIKA_JWT_SECRET SEIKA_STORAGE_KEY SEIKA_ROOT_PASSWORD POSTGRES_PASSWORD REDIS_PASSWORD LIVEKIT_API_SECRET; do
    printf -v "$variable" '%s' "$(openssl rand -hex 32)"
    export "${variable?}"
done
docker compose --env-file /dev/null -f deploy/docker-compose.yml config --quiet
