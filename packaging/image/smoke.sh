#!/usr/bin/env bash
set -euo pipefail

IMAGE="${1:?Usage: smoke.sh <image>}"

# BuildKit may emit a separate empty WORKDIR layer. Only the complete Ubuntu copy may contain files.
docker image history --no-trunc --format '{{.Size}}' "$IMAGE" | awk '
    $1 != "0B" { layers++ }
    END { print "Non-empty filesystem layers:", layers; exit layers != 1 }
'
docker run --rm --network=none --entrypoint /bin/sh "$IMAGE" -ec '
    test "$PWD" = /app
    test -s /etc/os-release
    if test -e /usr/bin/pebble || command -v pebble; then exit 1; fi
'

# 1. Verify binary starts and prints version
VERSION_OUT="$(docker run --rm --network=none "$IMAGE" --version)"
echo "Binary version: $VERSION_OUT"
test "$VERSION_OUT" = "seika-server $(<VERSION)"

# 2. Verify config validation succeeds with complete environment
export SEIKA_JWT_SECRET SEIKA_STORAGE_KEY LIVEKIT_API_SECRET
SEIKA_JWT_SECRET=$(openssl rand -hex 32)
SEIKA_STORAGE_KEY=$(openssl rand -hex 32)
LIVEKIT_API_SECRET=$(openssl rand -hex 32)
CONFIG_OUT="$(docker run --rm --network=none \
  -e SEIKA_DOMAIN=smoke.invalid \
  -e DATABASE_URL=postgres://127.0.0.1:5432/seika \
  -e SEIKA_JWT_SECRET \
  -e SEIKA_STORAGE_KEY \
  -e LIVEKIT_API_SECRET \
  "$IMAGE" --check-config)"
test "$CONFIG_OUT" = "config ok"

# 3. Verify non-root user and bundled i18n/admin assets
docker run --rm --network=none --entrypoint /bin/sh "$IMAGE" -c '
  test "$(id -u)" != "0"
  test -f /app/admin-ui/index.html
  test -f /app/languages/English.ini
  test -f /app/languages/Russian.ini
'

bash packaging/image/database.sh "$IMAGE"
echo "Smoke checks passed."
