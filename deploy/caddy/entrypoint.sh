#!/bin/sh
# Check the required settings, then write the optional MDK demo routes and
# start Caddy. Nothing here defaults to a particular deployment: an unset
# required variable stops the container with its name.
set -eu

fail() { printf 'hashu-caddy: %s\n' "$*" >&2; exit 1; }

[ -n "${HASHU_DOMAIN:-}" ] || fail "HASHU_DOMAIN is not set: the public DNS name of this mint (e.g. mint.example.com), pointing at this machine"
case "$HASHU_DOMAIN" in
  *://*|*/*) fail "HASHU_DOMAIN must be a bare host name like mint.example.com (got $HASHU_DOMAIN)" ;;
esac

# The splash page's link preview tags (og:url, og:image, twitter:image)
# need absolute URLs: point them at the first of HASHU_EXTRA_DOMAINS, the
# site's main name. Without extra domains the splash page isn't served.
first_extra=$(printf '%s' "${HASHU_EXTRA_DOMAINS:-}" | awk '{print $1}')
if [ -n "$first_extra" ]; then
  case "$first_extra" in
    *[!A-Za-z0-9.:-]*) fail "HASHU_EXTRA_DOMAINS must be bare host names like example.com (got $first_extra)" ;;
  esac
  sed -i "s|__HASHU_SITE_ORIGIN__|https://$first_extra|g" /srv/site/index.html
fi

GEN=/etc/caddy/generated
mkdir -p "$GEN"
if [ -n "${HASHU_MDK_DOMAIN:-}" ]; then
  # MDK dashboard demo: /mdk on the mint redirects to its own host, which
  # serve.js in the mdk container answers (compose profile "mdk").
  cat > "$GEN/mdk-routes.caddy" <<ROUTES
redir /mdk https://{\$HASHU_MDK_DOMAIN}/ 302
redir /mdk/ https://{\$HASHU_MDK_DOMAIN}/ 302
ROUTES
  cat > "$GEN/mdk-site.caddy" <<SITE
{\$HASHU_MDK_DOMAIN} {
	encode gzip
	reverse_proxy mdk:3030
}
SITE
else
  echo "# MDK demo off (HASHU_MDK_DOMAIN unset)" > "$GEN/mdk-routes.caddy"
  echo "# MDK demo off (HASHU_MDK_DOMAIN unset)" > "$GEN/mdk-site.caddy"
fi

if [ -n "${HASHU_APP_DOMAIN:-}" ]; then
  case "$HASHU_APP_DOMAIN" in
    *://*|*/*) fail "HASHU_APP_DOMAIN must be a bare host name like app.example.com (got $HASHU_APP_DOMAIN)" ;;
  esac
  # hashu.me wallet PWA, built into this image at /srv/app. A single-page
  # app: unknown paths get index.html. The service worker and manifest
  # must not be cached, or installed wallets never see an update.
  cat > "$GEN/app-site.caddy" <<SITE
{\$HASHU_APP_DOMAIN} {
	import security_headers
	encode gzip
	root * /srv/app
	@fresh path /sw.js /manifest.json /index.html /
	header @fresh Cache-Control "no-cache"
	try_files {path} /index.html
	file_server
}
SITE
else
  echo "# hashu.me wallet off (HASHU_APP_DOMAIN unset)" > "$GEN/app-site.caddy"
fi

if [ -n "${HASHU_OPERATOR_APP_DOMAIN:-}" ]; then
  case "$HASHU_OPERATOR_APP_DOMAIN" in
    *://*|*/*) fail "HASHU_OPERATOR_APP_DOMAIN must be a bare host name like operator.example.com (got $HASHU_OPERATOR_APP_DOMAIN)" ;;
  esac
  # Hashu Operator PWA (hashu.me built with HASHU_APP=operator), at
  # /srv/operator. Its own origin keeps operator sign-ins apart from the
  # wallet's vouchers; it calls each mint's /operator/api with a bearer
  # token. Cached like the wallet.
  cat > "$GEN/operator-app-site.caddy" <<SITE
{\$HASHU_OPERATOR_APP_DOMAIN} {
	import security_headers
	encode gzip
	root * /srv/operator
	@fresh path /sw.js /manifest.json /index.html /
	header @fresh Cache-Control "no-cache"
	try_files {path} /index.html
	file_server
}
SITE
else
  echo "# Hashu Operator app off (HASHU_OPERATOR_APP_DOMAIN unset)" > "$GEN/operator-app-site.caddy"
fi

if [ -n "${HASHU_SUPPLIER_DOMAIN:-}" ]; then
  case "$HASHU_SUPPLIER_DOMAIN" in
    *://*|*/*|\**) fail "HASHU_SUPPLIER_DOMAIN must be a bare domain like example.com (got $HASHU_SUPPLIER_DOMAIN)" ;;
  esac
  # Supplier mints at <name>.$HASHU_SUPPLIER_DOMAIN, like *.$HASHU_DOMAIN
  # in the Caddyfile. Hosts with their own site block (www, app, the mint)
  # still go there: Caddy prefers the exact name over the wildcard.
  cat > "$GEN/supplier-site.caddy" <<SITE
*.{\$HASHU_SUPPLIER_DOMAIN} {
	tls {
		on_demand
	}
	import security_headers
	encode gzip
	import units_page
	import preview_image
	handle {
		reverse_proxy hashu:8085
	}
}
SITE
else
  echo "# supplier domain off (HASHU_SUPPLIER_DOMAIN unset)" > "$GEN/supplier-site.caddy"
fi

# Other names of the mine (HASHU_MINE_ALIASES): the Caddyfile serves each
# like $HASHU_DOMAIN; here, supplier mints under each (<name>.<alias>), as
# *.$HASHU_DOMAIN is for the primary name.
: > "$GEN/alias-site.caddy"
for alias in ${HASHU_MINE_ALIASES:-}; do
  case "$alias" in
    *[!A-Za-z0-9.-]*|.*|*..*) fail "HASHU_MINE_ALIASES must be bare host names like mint.example.com, space separated (got $alias)" ;;
  esac
  [ "$alias" = "$HASHU_DOMAIN" ] && fail "HASHU_MINE_ALIASES lists HASHU_DOMAIN ($alias): list only the mine's other names"
  cat >> "$GEN/alias-site.caddy" <<SITE
*.$alias {
	tls {
		on_demand
	}
	import security_headers
	encode gzip
	import units_page
	import preview_image
	handle {
		reverse_proxy hashu:8085
	}
}
SITE
done
[ -s "$GEN/alias-site.caddy" ] || echo "# no mine aliases (HASHU_MINE_ALIASES unset)" > "$GEN/alias-site.caddy"

exec "$@"
