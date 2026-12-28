#!/usr/bin/env bash
# Installs FileList Cinema and qBittorrent in Docker, then registers http://cinema.local.
# Usage: sudo bash install.sh        (safe to run again; logins and movies are kept)
set -euo pipefail
cd "$(dirname "$(readlink -f "$0")")"
fail() { echo "ERROR: $*" >&2; exit 1; }

[ "$(id -u)" = 0 ] || fail "run it with sudo: sudo bash install.sh"
owner=${SUDO_USER:-}
[ -n "$owner" ] && [ "$owner" != root ] || fail "run it with sudo from your own account, not as root"
uid=$(id -u "$owner"); gid=$(id -g "$owner")
movies=${MOVIES_DIR:-$(getent passwd "$owner" | cut -d: -f6)/movies}

docker compose version >/dev/null 2>&1 || fail "Docker Compose is missing. Nothing was changed."
command -v app-name >/dev/null || fail "app-name was not found. Nothing was changed."
if [ -z "$(docker ps -q --filter name='^filelist-cinema$')" ] && [ -n "$(ss -Hltn 'sport = :3000')" ]; then
  fail "port 3000 is already in use. Nothing was changed."
fi

install -d -o "$uid" -g "$gid" config config/data qbittorrent qbittorrent/qBittorrent "$movies"
printf 'PUID=%s\nPGID=%s\nMOVIES_DIR=%s\nTZ=%s\n' "$uid" "$gid" "$movies" \
  "$(cat /etc/timezone 2>/dev/null || echo Etc/UTC)" > .env

# Give the app the graphics chip, for faster video conversion
rm -f compose.override.yaml
render=$(ls /dev/dri/renderD* 2>/dev/null | head -n 1 || true)
if [ -n "$render" ]; then
  cat > compose.override.yaml <<YAML
# Written by install.sh
services:
  cinema:
    devices: ["$render:$render"]
    group_add: ["$(stat -c %g "$render")"]
YAML
fi

echo "> Building the app image (downloads ffmpeg, can take several minutes)"
docker compose build

# First run only: a random qBittorrent password, shared with the app so nobody has to type it
if [ ! -e config/.env ] && [ ! -e qbittorrent/qBittorrent/qBittorrent.conf ]; then
  umask 077
  password=$(docker run --rm filelist-cinema:local openssl rand -hex 16)
  salt=$(docker run --rm filelist-cinema:local openssl rand -hex 16)
  hash=$(docker run --rm filelist-cinema:local openssl kdf -binary -keylen 64 -kdfopt digest:SHA512 \
    -kdfopt "pass:$password" -kdfopt "hexsalt:$salt" -kdfopt iter:100000 PBKDF2 | base64 -w0)
  salt64=$(printf "$(printf '%s' "$salt" | sed 's/../\\x&/g')" | base64 -w0)
  cat > qbittorrent/qBittorrent/qBittorrent.conf <<CONF
[BitTorrent]
Session\\DefaultSavePath=/downloads/
Session\\Port=6881

[LegalNotice]
Accepted=true

[Preferences]
WebUI\\Address=*
WebUI\\Port=8081
WebUI\\ServerDomains=*
WebUI\\Username=admin
WebUI\\Password_PBKDF2="@ByteArray($salt64:$hash)"
CONF
  printf 'QBIT_URL=http://qbittorrent:8081\nQBIT_USERNAME=admin\nQBIT_PASSWORD=%s\n' "$password" > config/.env
  chown "$uid:$gid" config/.env qbittorrent/qBittorrent/qBittorrent.conf
  umask 022
fi

echo "> Starting the containers"
docker compose up -d
for _ in $(seq 60); do
  docker exec filelist-cinema curl -fsS -o /dev/null http://127.0.0.1:3000/icon.png 2>/dev/null && ok=1 && break
  sleep 2
done
[ "${ok:-}" = 1 ] || { docker logs --tail 30 filelist-cinema; fail "the app did not start; its log is above"; }

# The app tests the graphics chip when it starts
for _ in $(seq 60); do
  encoder=$(docker logs "$(docker compose ps -q cinema)" 2>&1 | grep -E '^(Video encoder|GPU encoding)' || true)
  case $encoder in *"Video encoder"*) break ;; esac
  sleep 1
done
echo "> ${encoder:-Video encoder: not known yet}"

if app-name list | grep -qw cinema; then
  echo "> cinema is already registered in app-name; leaving it as it is"
else
  echo "> Registering cinema.local"
  app-name add cinema 3000
fi
echo
echo "Done. Open http://cinema.local and enter your FileList login. Movies go to $movies"
