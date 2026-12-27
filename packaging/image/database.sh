#!/usr/bin/env bash
# Use a private, disposable PostgreSQL cluster in each CI job.
set -euo pipefail
name="seika-check-$(openssl rand -hex 8)"
pg=$(awk '/image: postgres:/{print $2}' deploy/docker-compose.yml)
test -n "$pg"
grep -q 'seika_pg18:/var/lib/postgresql$' deploy/docker-compose.yml
volume=$(docker volume create)
cleanup() {
    docker rm -fv "$name-app" "$name-db" >/dev/null 2>&1 || true
    docker network rm "$name" >/dev/null 2>&1 || true
    docker volume rm "$volume" >/dev/null
}
trap cleanup EXIT
docker network create "$name" >/dev/null
export POSTGRES_PASSWORD
POSTGRES_PASSWORD=$(openssl rand -hex 20)
start_db() {
    docker run -d --name "$name-db" --network "$name" -p 127.0.0.1::5432 \
        -e POSTGRES_PASSWORD -e POSTGRES_USER=seika -e POSTGRES_DB=seika \
        -v "$volume:/var/lib/postgresql" "$pg" >/dev/null
    for attempt in {1..60}; do
        if docker exec "$name-db" pg_isready -h 127.0.0.1 -U seika -d seika >/dev/null; then return; fi
        sleep 1
    done
    exit 1
}
start_db
if [[ $# == 0 ]]; then
    port=$(docker port "$name-db" 5432/tcp | cut -d: -f2)
    DATABASE_URL="postgres://seika:$POSTGRES_PASSWORD@127.0.0.1:$port/seika" cargo test --locked -- --ignored --test-threads=1
    docker stop "$name-db" >/dev/null
    docker rm -v "$name-db" >/dev/null
    start_db
    docker exec "$name-db" psql -U seika -d seika -v ON_ERROR_STOP=1 -c 'SELECT id FROM messages LIMIT 1'
    exit
fi
export DATABASE_URL="postgres://seika:$POSTGRES_PASSWORD@$name-db:5432/seika"
export SEIKA_ROOT_PASSWORD SEIKA_STORAGE_KEY SEIKA_JWT_SECRET LIVEKIT_API_SECRET
SEIKA_ROOT_PASSWORD=$(openssl rand -hex 20)
SEIKA_STORAGE_KEY=$(openssl rand -hex 32)
SEIKA_JWT_SECRET=$(openssl rand -hex 32)
LIVEKIT_API_SECRET=$(openssl rand -hex 32)
docker run -d --name "$name-app" --network "$name" -p 127.0.0.1::8080 -p 127.0.0.1::8081 \
    -e SEIKA_DOMAIN=smoke.invalid -e REGISTRATION_MODE=open -e DATABASE_URL -e SEIKA_ROOT_PASSWORD \
    -e SEIKA_STORAGE_KEY -e SEIKA_JWT_SECRET -e LIVEKIT_API_SECRET "$1" >/dev/null
export PUBLIC_PORT ADMIN_PORT
PUBLIC_PORT=$(docker port "$name-app" 8080/tcp | cut -d: -f2)
ADMIN_PORT=$(docker port "$name-app" 8081/tcp | cut -d: -f2)
curl --fail --retry 30 --retry-connrefused --retry-delay 1 --retry-all-errors "http://127.0.0.1:$PUBLIC_PORT/api/v1/ready"
python3 packaging/image/session.py
docker stop "$name-db" >/dev/null
test "$(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:$PUBLIC_PORT/api/v1/ready")" = 503
