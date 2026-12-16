#!/bin/sh
set -eu

CLUSTER="${ORACLE_SOLANA_CLUSTER:-${SOLANA_CLUSTER:-}}"
if [ -z "$CLUSTER" ]; then
    echo "ORACLE_SOLANA_CLUSTER or SOLANA_CLUSTER must be set" >&2
    exit 1
fi

mkdir -p /etc/supervisor/conf.d
cat > /etc/supervisor/conf.d/real_time_pricing_oracle.conf <<EOF_CONFIG
[program:price-oracle]
command=env SOLANA_CLUSTER="${CLUSTER}" ephemeral-pricing-oracle --catalog
autostart=true
autorestart=true
stdout_logfile=/dev/stdout
stderr_logfile=/dev/stderr
stdout_logfile_maxbytes=0
stderr_logfile_maxbytes=0
EOF_CONFIG
