#!/usr/bin/env bash
set -euo pipefail

IMAGE="${1:?Usage: smoke.sh <image>}"

# 1. Verify binary starts and prints version
VERSION_OUT="$(docker run --rm --network=none "$IMAGE" --version)"
echo "Binary version: $VERSION_OUT"
test -n "$VERSION_OUT"

# 2. Verify config validation succeeds with complete environment
CONFIG_OUT="$(docker run --rm --network=none \
  -e SEIKA_DOMAIN=smoke.invalid \
  -e DATABASE_URL=postgres://seika:pass@127.0.0.1:5432/seika \
  -e SEIKA_JWT_SECRET=0123456789abcdef0123456789abcdef \
  -e SEIKA_STORAGE_KEY=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef \
  -e LIVEKIT_API_SECRET=0123456789abcdef0123456789abcdef \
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
