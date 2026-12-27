#!/usr/bin/env bash
# Instala ou atualiza o CobaltDeck com o backend Rust no Debian 13.
# Uso: sudo bash deploy/install-rust.sh [--no-build] [--no-rust]
#
# Instala o Rust automaticamente (rustup stable em /opt/rust) quando não houver
# uma toolchain compatível. Use --no-rust para proibir o download (offline) ou
# --no-build para usar um binário já compilado e não precisar de Rust agora.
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
RUST_DIR=/opt/rust
RUSTUP_DIR=/opt/rustup
BUILD=1
RUST_AUTO=1
for arg in "$@"; do
  case "$arg" in
    --no-build) BUILD=0 ;;
    --no-rust) RUST_AUTO=0 ;;
    *) echo "Argumento desconhecido: $arg"; exit 2 ;;
  esac
done

export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
# Runtime (PAM via dlopen, ferramentas de disco/rede/mídia). Sem Python.
apt-get install -y -qq libpam0g iproute2 util-linux smartmontools mdadm lvm2 \
  cifs-utils file openssl openssh-client ipmitool mt-st xorriso eject

BIN="$SRC/rust/target/release/cobaltdeck"
AGENT_BIN="$SRC/rust/target/release/cobaltdeck-agent"
CARGO_BIN=""
CARGO_HOME_SAVED=""
RUSTUP_HOME_SAVED=""

# O Cargo.lock atual usa crates com MSRV 1.88 (icu via idna/reqwest). O cargo
# 1.85 do apt do Debian 13 não compila: exigimos >= 1.88 e, se faltar,
# instalamos uma toolchain estável via rustup.
cargo_ok() {
  local cargo="$1" versao major minor
  [[ -n "$cargo" && -x "$cargo" ]] || return 1
  versao="$("$cargo" --version 2>/dev/null | awk '{print $2}')" || return 1
  major="${versao%%.*}"
  minor="${versao#*.}"
  minor="${minor%%.*}"
  [[ "$major" =~ ^[0-9]+$ && "$minor" =~ ^[0-9]+$ ]] || return 1
  (( major > 1 || (major == 1 && minor >= 88) ))
}

# Seleciona uma toolchain utilizável e descobre o RUSTUP_HOME dela (os
# binários do rustup são proxies e precisam da variável para achar o toolchain,
# inclusive quando o auto update compila em segundo plano sob systemd).
selecionar_cargo() {
  local cargo="$1" bin_dir cargo_home rustup_home real
  [[ -n "$cargo" && -x "$cargo" ]] || return 1
  bin_dir="$(dirname "$cargo")"
  real="$(readlink -f "$cargo" 2>/dev/null || echo "$cargo")"
  CARGO_HOME_SAVED=""
  RUSTUP_HOME_SAVED=""
  if [[ "$(basename "$real")" == "rustup" || "$cargo" -ef "$bin_dir/rustup" ]]; then
    cargo_home="${CARGO_HOME:-$(dirname "$bin_dir")}"
    if [[ "$cargo_home" == "$RUST_DIR" ]]; then
      rustup_home="$RUSTUP_DIR"
    elif [[ "$cargo_home" == */.cargo ]]; then
      rustup_home="${cargo_home%/.cargo}/.rustup"
    else
      rustup_home="$(dirname "$cargo_home")/rustup"
    fi
    rustup_home="${RUSTUP_HOME:-$rustup_home}"
    if [[ ! -d "$rustup_home" ]]; then
      # Proxy do rustup sem o toolchain correspondente: não serve.
      CARGO_BIN=""
      return 1
    fi
    CARGO_HOME="$cargo_home" RUSTUP_HOME="$rustup_home" cargo_ok "$cargo" || return 1
    CARGO_HOME_SAVED="$cargo_home"
    RUSTUP_HOME_SAVED="$rustup_home"
  else
    cargo_ok "$cargo" || return 1
  fi
  CARGO_BIN="$cargo"
  return 0
}

# Preferência: toolchain do sistema em /opt/rust → cargo do root → cargo de
# quem chamou o sudo → cargo do PATH. `sudo` costuma limpar o PATH.
procurar_cargo() {
  local candidato
  for candidato in \
    "$RUST_DIR/bin/cargo" \
    "/root/.cargo/bin/cargo" \
    "${SUDO_USER:+/home/$SUDO_USER/.cargo/bin/cargo}" \
    "$(command -v cargo 2>/dev/null || true)"; do
    if selecionar_cargo "$candidato"; then
      return 0
    fi
  done
  return 1
}

if [[ $BUILD -eq 1 ]]; then
  apt-get install -y -qq build-essential pkg-config libssl-dev ca-certificates curl

  procurar_cargo || true

  if [[ -z "$CARGO_BIN" ]]; then
    if [[ $RUST_AUTO -eq 0 ]]; then
      echo "Rust >= 1.88 não encontrado e --no-rust foi usado." >&2
      echo "Instale com: curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y" >&2
      echo "ou rode o instalador sem --no-rust / use --no-build com um binário pronto." >&2
      exit 1
    fi
    echo "Rust >= 1.88 não encontrado; instalando a toolchain stable via rustup em $RUST_DIR…"
    install -d -m 755 "$RUST_DIR" "$RUSTUP_DIR"
    if ! curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
        | env RUSTUP_HOME="$RUSTUP_DIR" CARGO_HOME="$RUST_DIR" \
            sh -s -- -y --no-modify-path --profile minimal --default-toolchain stable; then
      echo "Falha ao instalar o Rust. Verifique a conexão com https://static.rust-lang.org" >&2
      echo "ou instale manualmente (https://rustup.rs) e rode de novo; para usar um" >&2
      echo "binário já compilado sem Rust, rode com --no-build." >&2
      exit 1
    fi
    CARGO_BIN="$RUST_DIR/bin/cargo"
    CARGO_HOME_SAVED="$RUST_DIR"
    RUSTUP_HOME_SAVED="$RUSTUP_DIR"
    if ! CARGO_HOME="$RUST_DIR" RUSTUP_HOME="$RUSTUP_DIR" cargo_ok "$CARGO_BIN"; then
      echo "O rustup terminou mas $CARGO_BIN não executou corretamente." >&2
      exit 1
    fi
  fi

  if [[ -n "$CARGO_HOME_SAVED" ]]; then
    export CARGO_HOME="$CARGO_HOME_SAVED"
  fi
  if [[ -n "$RUSTUP_HOME_SAVED" ]]; then
    export RUSTUP_HOME="$RUSTUP_HOME_SAVED"
  fi
  export PATH="$(dirname "$CARGO_BIN"):$PATH"

  # Build a partir de uma tag embute a própria tag como versão: sem isso o
  # painel recém-instalado se ofereceria como atualização para sempre.
  BUILD_VERSION="$(git -C "$SRC" describe --tags --exact-match 2>/dev/null || true)"
  echo "Compilando o backend Rust (release${BUILD_VERSION:+ $BUILD_VERSION}) com $("$CARGO_BIN" --version | awk '{print "cargo " $2}')…"
  ( cd "$SRC/rust" && PANEL_BUILD_VERSION="$BUILD_VERSION" "$CARGO_BIN" build --release --locked )
else
  # O pacote de release traz os dois executáveis no diretório raiz.
  if [[ ! -x "$BIN" && -x "$SRC/cobaltdeck" ]]; then
    BIN="$SRC/cobaltdeck"
    AGENT_BIN="$SRC/cobaltdeck-agent"
  fi
  # Sem compilar agora: ainda registra uma toolchain existente para o auto
  # update conseguir usar o modo fonte depois (sem baixar nada neste momento).
  procurar_cargo || true
fi
if [[ ! -x "$BIN" ]]; then
  echo "Binário não encontrado: $BIN" >&2
  exit 1
fi
if [[ ! -f "$SRC/static/index.html" ]]; then
  echo "Frontend não encontrado: $SRC/static/index.html" >&2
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
  ( umask 077; tar -C "$DATA" -czf "$BACKUP" . )
  echo "Backup dos dados: $BACKUP"
fi

# 3. Instala binários e frontend.
install -Dm755 "$BIN" "$DEST/cobaltdeck"
if [[ -x "$AGENT_BIN" ]]; then
  install -Dm755 "$AGENT_BIN" "$DEST/cobaltdeck-agent"
fi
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

# O auto update roda dentro do systemd, que não herda o PATH do sudo/root.
# Grava a toolchain usada no build para o modo fonte continuar compilando.
persistir_env() {
  local key="$1" value="$2" file=/etc/painel/painel.env
  touch "$file"
  if grep -q "^${key}=" "$file"; then
    ( umask 077; awk -v k="$key" -v v="$value" '
      $0 ~ "^" k "=" { print k "=" v; achou = 1; next }
      { print }
      END { if (!achou) print k "=" v }
    ' "$file" > "$file.tmp" )
    mv "$file.tmp" "$file"
  else
    printf '%s=%s\n' "$key" "$value" >> "$file"
  fi
}
if [[ -n "$CARGO_BIN" ]]; then
  persistir_env PANEL_CARGO "$CARGO_BIN"
  if [[ -n "$CARGO_HOME_SAVED" ]]; then
    persistir_env CARGO_HOME "$CARGO_HOME_SAVED"
  fi
  if [[ -n "$RUSTUP_HOME_SAVED" ]]; then
    persistir_env RUSTUP_HOME "$RUSTUP_HOME_SAVED"
  fi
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
if [[ -n "$CARGO_BIN" ]]; then
  echo "Rust para atualizações pelo modo fonte: $CARGO_BIN ($("$CARGO_BIN" --version 2>/dev/null | awk '{print $2}'))"
fi
echo "Pronto! Acesse: https://${IP_OUT:-localhost}:9443  (certificado autoassinado)"
echo "Dados preservados em $DATA (backup em /var/backups/painel-pre-rust-*.tar.gz)."
