#!/usr/bin/env bash
# Instala ou atualiza o painel no Debian 13.
# Uso: sudo bash deploy/install.sh
set -euo pipefail

if [[ $EUID -ne 0 ]]; then
  echo "Execute como root: sudo bash deploy/install.sh"
  exit 1
fi

SRC="$(cd "$(dirname "$0")/.." && pwd)"
DEST=/opt/painel

export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq python3 python3-venv python3-dev gcc libpam0g-dev iproute2 util-linux \
  smartmontools mdadm lvm2 cifs-utils file openssl ipmitool mt-st xorriso eject
# Opcionais: zfsutils-linux (ZFS) e dvd+rw-tools (alternativa para gravação óptica).

mkdir -p "$DEST" /etc/painel/tls /var/lib/painel /mnt/painel
rm -rf "$DEST/app" "$DEST/static"
cp -r "$SRC/app" "$SRC/static" "$SRC/run.py" "$SRC/requirements.txt" "$DEST/"

if [[ ! -d "$DEST/venv" ]]; then
  python3 -m venv "$DEST/venv"
fi
"$DEST/venv/bin/pip" install --quiet --upgrade -r "$DEST/requirements.txt"

if [[ ! -f /etc/painel/tls/cert.pem ]]; then
  MAIN_IP="$(hostname -I | awk '{print $1}')"
  SAN="DNS:$(hostname)"
  [[ -n "$MAIN_IP" ]] && SAN="${SAN},IP:${MAIN_IP}"
  openssl req -x509 -newkey rsa:3072 -nodes -days 3650 \
    -subj "/CN=$(hostname)" \
    -addext "subjectAltName=${SAN}" \
    -keyout /etc/painel/tls/key.pem -out /etc/painel/tls/cert.pem
  chmod 600 /etc/painel/tls/key.pem
fi

if [[ ! -f /etc/painel/painel.env ]]; then
  cat > /etc/painel/painel.env <<'EOF'
PANEL_HOST=0.0.0.0
PANEL_PORT=9443
# Grupos que podem entrar (separados por vírgula). Root sempre pode.
PANEL_ALLOWED_GROUPS=sudo,root
EOF
fi

install -m 644 "$SRC/deploy/painel.service" /etc/systemd/system/painel.service
systemctl daemon-reload
systemctl enable painel >/dev/null 2>&1 || true
systemctl restart painel

IP_OUT="$(hostname -I | awk '{print $1}')"
echo "Pronto! Acesse: https://${IP_OUT:-localhost}:9443  (certificado autoassinado)"
