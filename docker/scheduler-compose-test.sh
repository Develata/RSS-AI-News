#!/bin/sh
# Use the shipped Compose service and a disposable installation. The two jobs
# share a crontab: a CLI failure must be visible and a successful migration
# must reach the host bind mount.
set -eu
image=${1:?usage: scheduler-compose-test.sh LOCAL_SCHEDULER_IMAGE}
repo=$(cd "$(dirname "$0")/.." && pwd)
case $# in
    1) mode=standalone; work=$(mktemp -d "${TMPDIR:-/tmp}/rss-compose-XXXXXXXX");;
    3) mode=$2; work=$3
       case "$mode" in --run|--down) ;; *) exit 2;; esac
       test -d "$work" || exit 2;;
    *) exit 2;;
esac
project=$(basename "$work" | tr '[:upper:]' '[:lower:]')
export RSS_ACCEPTANCE_IMAGE="$image" RSS_ACCEPTANCE_CONTAINER="$project-scheduler"
compose() {
    docker compose --env-file "$work/.env" -p "$project" -f "$work/compose.yml" -f "$work/override.yml" "$@"
}
down() {
    # If setup was killed before "up", no resource exists and the Compose
    # files may still be incomplete.
    test ! -f "$work/ready-to-start" || compose down --timeout 3
}
# Invoked indirectly through the standalone EXIT trap.
# shellcheck disable=SC2329
cleanup() {
    result=$?
    trap - EXIT HUP INT TERM
    if down; then rm -rf "$work"; else
        echo "Compose cleanup failed; retained workspace $work" >&2
        result=1
    fi
    exit "$result"
}
# Compose interpolates the caller's environment before env_file values.
unset DATABASE_URL OPENAI_API_KEY OPENAI_BASE_URL GITHUB_TOKEN GH_PUBLISH_TOKEN RSSHUB_BASE_URL RSS_CRON_COMMAND RSS_CRON_SCHEDULE TZ
case "$mode" in
    --down) down; exit;;
    standalone) trap cleanup EXIT; trap 'exit 1' HUP INT TERM;;
esac
cp "$repo/docker/docker-compose.scheduler.yml" "$work/compose.yml"
mkdir -p "$work/configs/categories" "$work/data" "$work/logs" "$work/output"
cp "$repo/configs/app.toml.example" "$work/configs/app.toml"
cp "$repo/configs/categories/ai.toml.example" "$work/configs/categories/ai.toml"
# Only this temp directory is shared with the image's non-root uid.
chmod 777 "$work/data"
cat > "$work/.env" <<'ENV'
DATABASE_URL=
OPENAI_API_KEY=
OPENAI_BASE_URL=
RSS_CRON_SCHEDULE=invalid
ENV
cat > "$work/crontab" <<'CRON'
*/2 * * * * * * /usr/local/bin/rss-ai-news validate-config 'compose fixture'
*/2 * * * * * * /usr/local/bin/rss-ai-news --config-dir /app/configs migrate run && touch /app/data/migration-completed
CRON
cat > "$work/override.yml" <<'YAML'
networks:
  1panel-network:
    external: false
services:
  rss-ai-news-scheduler:
    image: ${RSS_ACCEPTANCE_IMAGE}
    container_name: ${RSS_ACCEPTANCE_CONTAINER}
    restart: "no"
    volumes:
      - ./crontab:/app/crontab:ro
YAML
: > "$work/ready-to-start"
service=rss-ai-news-scheduler
compose up -d --no-build --pull never "$service"
remaining=60
while [ "$remaining" -gt 0 ]; do
    remaining=$((remaining - 1))
    if test "$(docker inspect --format '{{.State.Running}}' "$RSS_ACCEPTANCE_CONTAINER")" != true; then break; fi
    if test -f "$work/data/migration-completed" && compose logs --no-color --tail 100 "$service" 2>&1 | grep -Fq "unexpected argument 'compose fixture'"; then
        test -s "$work/data/rss-ai-news.db"
        compose exec -T "$service" /usr/local/bin/rss-ai-news --config-dir /app/configs migrate check
        exit 0
    fi
    sleep 1
done
compose logs --no-color --tail 50 "$service" >&2
echo "missing completed migration or CLI failure feedback in file-mode Compose scheduler" >&2
exit 1
