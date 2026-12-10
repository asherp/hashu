# Tor onion service for a Hashu mine (compose profile "tor"). Publishes the
# mine's site as http://<key>.onion; the key lives in the tor_keys volume.
FROM alpine:3.22
RUN apk add --no-cache tor socat
COPY entrypoint.sh /entrypoint.sh
RUN chmod 0755 /entrypoint.sh
ENTRYPOINT ["/entrypoint.sh"]
