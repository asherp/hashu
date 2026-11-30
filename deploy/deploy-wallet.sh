#!/usr/bin/env bash
# Pull the newest caddy image (the hashu.me wallet and operator app are
# baked into it) and recreate only the caddy container. The mint, relay,
# phoenixd and the ops database keep running.
#
# The images workflow's deploy-wallet job runs this over SSH after a merge
# to asherp/hashu.me main. Its key is pinned to this script in the
# server's authorized_keys (see deploy/README.md, "Deploying wallet merges
# automatically"), so the key can do nothing else. Running it by hand is
# fine too.
#
# HTTPS (mint API, landing pages, wallet) drops for the second or two
# caddy takes to restart; certificates persist in the caddy_data volume.
# Stratum is unaffected: miners connect to the relay, not to caddy.
set -euo pipefail

cd "$(dirname "$(readlink -f "$0")")"

# One deploy at a time (two quick merges each trigger one).
exec 9>/tmp/hashu-deploy-wallet.lock
flock 9

echo "deploy-wallet: pulling caddy"
docker compose pull --quiet caddy
# --no-deps: never start or recreate hashu (caddy depends_on it).
docker compose up -d --no-deps caddy
docker compose ps caddy
