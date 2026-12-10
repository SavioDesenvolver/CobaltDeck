#!/usr/bin/env bash
# Instala ou atualiza o CobaltDeck com o backend Rust no Debian 13.
# Uso: sudo bash deploy/install-rust.sh [--no-build]
#
# Substitui o serviço `painel` existente (Python) mantendo /var/lib/painel —
# os arquivos de estado têm os MESMOS nomes e formatos do backend Python, então
# não há conversão de dados; um backup é criado antes da troca.
set -euo pipefail

if [[ $EUID -ne 0 ]]; then
  echo "Execute como root: sudo bash deploy/install-rust.sh"
  exit 1
fi

SRC="$(cd "$(dirname "$0")/.." && pwd)"
DEST=/opt/painel
DATA=/var/lib/painel
BUILD=1
for arg in "$@"; do
  case "$arg" in
    --no-build) BUILD=0 ;;
    *) echo "Argumento desconhecido: $arg"; exit 2 ;;
  esac
done

export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
# Runtime (PAM via dlopen, ferramentas de disco/rede/mídia). Sem Python.
apt-get install -y -qq libpam0g iproute2 util-linux smartmontools mdadm lvm2 \
  cifs-utils file openssl ipmitool mt-st xorriso eject

BIN="$SRC/rust/target/release/cobaltdeck"
# `sudo` costuma limpar o PATH do usuário; procura o cargo do root e do
# usuário que chamou o sudo (rustup instala em ~/.cargo/bin).
for dir in "/root/.cargo/bin" "${SUDO_USER:+/home/$SUDO_USER/.cargo/bin}" "$HOME/.cargo/bin"; do
  if [[ -n "$dir" && -d "$dir" ]]; then
    PATH="$dir:$PATH"
  fi
done
export PATH

if [[ $BUILD -eq 1 ]]; then
  if ! command -v cargo >/dev/null 2>&1; then
    echo "cargo não encontrado. Instale o Rust (https://rustup.rs) ou use --no-build" >&2
    echo "com um binário já compilado em rust/target/release/cobaltdeck." >&2
    exit 1
  fi
  # Build a partir de uma tag embute a própria tag como versão: sem isso o
  # painel recém-instalado se ofereceria como atualização para sempre.
  BUILD_VERSION="$(git -C "$SRC" describe --tags --exact-match 2>/dev/null || true)"
  echo "Compilando o backend Rust (release${BUILD_VERSION:+ $BUILD_VERSION})…"
  ( cd "$SRC/rust" && PANEL_BUILD_VERSION="$BUILD_VERSION" cargo build --release )
fi
if [[ ! -x "$BIN" ]]; then
  echo "Binário não encontrado: $BIN" >&2
  exit 1
fi

mkdir -p "$DEST" /etc/painel/tls "$DATA" /mnt/painel

# 1. Para o serviço antigo antes de mexer nos dados/binário.
if command -v systemctl >/dev/null 2>&1; then
  systemctl stop painel >/dev/null 2>&1 || true
fi

# 2. Backup dos dados (mesmo layout é reaproveitado pelo Rust).
if [[ -d "$DATA" ]] && [[ -n "$(find "$DATA" -mindepth 1 -maxdepth 1 -print -quit 2>/dev/null)" ]]; then
  mkdir -p /var/backups
  BACKUP="/var/backups/painel-pre-rust-$(date +%Y%m%d-%H%M%S).tar.gz"
  tar -C "$DATA" -czf "$BACKUP" .
  echo "Backup dos dados: $BACKUP"
fi

# 3. Instala binário e frontend (o frontend NÃO é alterado).
install -Dm755 "$BIN" "$DEST/cobaltdeck"
rm -rf "$DEST/static"
cp -r "$SRC/static" "$DEST/static"

# 4. Certificado autoassinado (só se ainda não existir), igual ao deploy Python.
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

# 5. Unit systemd (mesmo nome `painel`, agora ExecStart do binário Rust).
if command -v systemctl >/dev/null 2>&1; then
  install -m 644 "$SRC/deploy/painel-rust.service" /etc/systemd/system/painel.service
  systemctl daemon-reload
  systemctl enable painel >/dev/null 2>&1 || true
  systemctl restart painel
else
  echo "aviso: systemctl não encontrado; unit NÃO instalada. Rode o binário manualmente:" >&2
  echo "  PANEL_STATIC_DIR=$DEST/static $DEST/cobaltdeck" >&2
fi

IP_OUT="$(hostname -I | awk '{print $1}')"
echo "Pronto! Acesse: https://${IP_OUT:-localhost}:9443  (certificado autoassinado)"
echo "Dados preservados em $DATA (backup em /var/backups/painel-pre-rust-*.tar.gz)."
