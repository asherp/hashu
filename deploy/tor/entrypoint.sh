#!/bin/sh
# Serve the mine as a Tor onion service.
#
#   onion:80 -> tor -> 127.0.0.1:8080 (socat) -> $HASHU_ONION_TARGET
#
# Tor wants an IP target, and caddy's IP changes whenever caddy is
# recreated (every wallet deploy), so socat resolves the compose name per
# connection instead. The onion key stays in /var/lib/tor (volume tor_keys:
# back it up, it IS the address). The address is copied to
# /onion/hostname for the mine, which lists it in its info (NUT-06 urls).
set -eu

fail() { printf 'hashu-tor: %s\n' "$*" >&2; exit 1; }

TARGET=${HASHU_ONION_TARGET:-caddy:8080}
case "$TARGET" in
  *[!A-Za-z0-9.:-]*|*:|:*|"") fail "HASHU_ONION_TARGET must be host:port (got $TARGET)" ;;
esac
case "$TARGET" in *:*) ;; *) fail "HASHU_ONION_TARGET must be host:port (got $TARGET)" ;; esac

HS=/var/lib/tor/hashu-mine
mkdir -p "$HS" /onion
chown -R tor:tor /var/lib/tor
chmod 0700 /var/lib/tor "$HS"

cat > /etc/tor/torrc <<TORRC
DataDirectory /var/lib/tor
User tor
SocksPort 0
Log notice stdout
HiddenServiceDir $HS
HiddenServicePort 80 127.0.0.1:8080
TORRC

socat TCP-LISTEN:8080,bind=127.0.0.1,fork,reuseaddr "TCP:$TARGET" &

# Tor writes the hostname file within a second of starting (before it has
# even reached the network); publish it for the mine.
(
  i=0
  while [ ! -s "$HS/hostname" ] && [ "$i" -lt 120 ]; do sleep 1; i=$((i + 1)); done
  if [ -s "$HS/hostname" ]; then
    cp "$HS/hostname" /onion/hostname.tmp && chmod 0644 /onion/hostname.tmp
    mv /onion/hostname.tmp /onion/hostname
    printf 'hashu-tor: onion address http://%s\n' "$(cat /onion/hostname)"
  else
    printf 'hashu-tor: no onion hostname after 120 s\n' >&2
  fi
) &

exec tor -f /etc/tor/torrc
