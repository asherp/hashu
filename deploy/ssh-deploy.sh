#!/usr/bin/env bash
# Forced command for the GitHub deploy key (.github/workflows/deploy.yml),
# so the key can run deploy.sh and nothing else. In the deploy user's
# ~/.ssh/authorized_keys:
#
#   restrict,command="/opt/hashu/deploy/ssh-deploy.sh" ssh-ed25519 AAAA... github-deploy
#
# sshd runs this whatever command the client asks for and passes that
# command in SSH_ORIGINAL_COMMAND. Only deploy.sh's own options go
# through: --git, --wait <seconds>, --force, --dry-run. Anything else is
# refused, so a leaked key can deploy the published images, not run a shell.
set -euo pipefail

DEPLOY_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)

read -r -a words <<< "${SSH_ORIGINAL_COMMAND:-}"
# The workflow sends "<dir>/deploy/deploy.sh <options>"; the path is ours
# to choose, so drop whatever the client named.
if [ ${#words[@]} -gt 0 ] && [[ "${words[0]}" == */deploy.sh || "${words[0]}" == deploy.sh ]]; then
  words=("${words[@]:1}")
fi

args=()
i=0
while [ $i -lt ${#words[@]} ]; do
  w=${words[$i]}
  case "$w" in
    --git|--force|--dry-run) args+=("$w") ;;
    --wait)
      i=$((i + 1))
      n=${words[$i]:-}
      case "$n" in ''|*[!0-9]*) echo "ssh-deploy: --wait needs a number of seconds" >&2; exit 2 ;; esac
      args+=(--wait "$n") ;;
    *) echo "ssh-deploy: refused: '$w' (this key may only run deploy.sh --git/--wait N/--force/--dry-run)" >&2; exit 2 ;;
  esac
  i=$((i + 1))
done

exec "$DEPLOY_DIR/deploy.sh" "${args[@]}"
