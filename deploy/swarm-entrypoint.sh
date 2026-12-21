#!/usr/bin/env bash
# Managed-Dyson boot wrapper. Provider credentials never enter the sandbox.
# Native CLI scratch/config lives on tmpfs so even non-secret session artefacts
# vanish with the pod; durable OAuth state is KMS-sealed by Swarm.
set -euo pipefail

subscription_root=/dev/shm/dyson-subscriptions
codex_root="${subscription_root}/codex"
claude_root="${subscription_root}/claude"

install -d -m 0700 "${subscription_root}"
if [[ "$(stat -f -c %T "${subscription_root}")" != "tmpfs" ]]; then
  echo "refusing to start: subscription credential store is not tmpfs" >&2
  exit 1
fi

install -d -m 0700 "${codex_root}"
install -d -m 0700 "${claude_root}"
if [[ ! -f "${codex_root}/config.toml" ]]; then
  printf '%s\n' 'cli_auth_credentials_store = "file"' > "${codex_root}/config.toml"
  chmod 0600 "${codex_root}/config.toml"
fi

# Cloudflare platform skill: seed into the managed Dyson workspace on every
# boot (excluded from cyber and companion runs).
cf_skill="${DYSON_HOME:-/var/lib/dyson}/workspace/skills/cloudflare"
if [[ "${SWARM_CYBER:-}" == "1" || "${SWARM_COMPANION:-}" == "1" || -e /etc/dyson/companion ]]; then
  rm -rf "${cf_skill}"
elif [[ -r /usr/local/share/dyson/cloudflare.md ]]; then
  install -d "${cf_skill}" 2>/dev/null || true
  install -m 0644 /usr/local/share/dyson/cloudflare.md "${cf_skill}/SKILL.md" 2>/dev/null || true
fi

export CODEX_HOME="${codex_root}"
export CLAUDE_CONFIG_DIR="${claude_root}"
exec /usr/local/bin/dyson "$@"
