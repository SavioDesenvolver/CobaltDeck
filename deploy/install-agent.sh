#!/usr/bin/env bash
# Instala o Agent opcional em um Node e faz enrollment por push HTTPS.
#
# Uso (token somente por ambiente, nunca como argumento):
#   sudo PANEL_AGENT_ENROLL_TOKEN='cde_...' bash deploy/install-agent.sh \
#     --master https://painel:9443 --node-id nd_... --fingerprint SHA256
#
# --fingerprint é recomendado para certificado autoassinado. Sem --ca-cert, o
# script obtém a chave pública do Master e só a aceita se o hash conferir.
set -euo pipefail

if [[ $EUID -ne 0 ]]; then
  echo "Execute como root: sudo bash deploy/install-agent.sh" >&2
  exit 1
fi

SRC="$(cd "$(dirname "$0")/.." && pwd)"
MASTER=""
NODE_ID=""
FINGERPRINT=""
CA_CERT=""
if [[ -x "$SRC/rust/target/release/cobaltdeck-agent" ]]; then
  BINARY="$SRC/rust/target/release/cobaltdeck-agent"
elif [[ -x "$SRC/cobaltdeck-agent" ]]; then
  # Layout do pacote de release (binário ao lado de deploy/ e static/).
  BINARY="$SRC/cobaltdeck-agent"
else
  BINARY="$SRC/rust/target/release/cobaltdeck-agent"
fi
REENROLL=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --master) MASTER="${2:-}"; shift 2 ;;
    --node-id) NODE_ID="${2:-}"; shift 2 ;;
    --fingerprint) FINGERPRINT="${2:-}"; shift 2 ;;
    --ca-cert) CA_CERT="${2:-}"; shift 2 ;;
    --binary) BINARY="${2:-}"; shift 2 ;;
    --reenroll) REENROLL=1; shift ;;
    -h|--help)
      sed -n '2,12p' "$0"
      exit 0
      ;;
    *) echo "Argumento desconhecido: $1" >&2; exit 2 ;;
  esac
done

if [[ -z "$MASTER" || -z "$NODE_ID" ]]; then
  echo "Informe --master https://HOST:PORTA e --node-id nd_...." >&2
  exit 2
fi
if [[ "$MASTER" != https://* ]]; then
  echo "O Master precisa usar HTTPS." >&2
  exit 2
fi
if [[ ! "$NODE_ID" =~ ^nd_[A-Za-z0-9_-]+$ ]]; then
  echo "Node ID inválido: $NODE_ID" >&2
  exit 2
fi
set +x
unset enroll_token
enroll_token="${PANEL_AGENT_ENROLL_TOKEN:-}"
unset PANEL_AGENT_ENROLL_TOKEN
if [[ -z "$enroll_token" && ( "$REENROLL" -eq 1 || ! -f /var/lib/cobaltdeck-agent/agent.json ) ]]; then
  echo "Defina PANEL_AGENT_ENROLL_TOKEN com o enrollment gerado no Master." >&2
  exit 2
fi
if ! command -v openssl >/dev/null 2>&1; then
  export DEBIAN_FRONTEND=noninteractive
  apt-get update -qq
  apt-get install -y -qq openssl ca-certificates
fi

DEST=/opt/painel
DATA=/var/lib/cobaltdeck-agent
ETC=/etc/cobaltdeck-agent
USER=cobaltdeck-agent
MASTER_CERT="$ETC/master.pem"

if [[ ! -x "$BINARY" ]]; then
  if ! command -v cargo >/dev/null 2>&1 && [[ ! -x /opt/rust/bin/cargo ]]; then
    echo "Binário não encontrado: $BINARY" >&2
    echo "Compile no projeto: cargo build --release --bin cobaltdeck-agent (exige libssl-dev)." >&2
    exit 1
  fi
  export DEBIAN_FRONTEND=noninteractive
  apt-get update -qq
  apt-get install -y -qq build-essential pkg-config libssl-dev ca-certificates
  CARGO="$(command -v cargo 2>/dev/null || echo /opt/rust/bin/cargo)"
  echo "Compilando cobaltdeck-agent…"
  (cd "$SRC/rust" && "$CARGO" build --release --locked --bin cobaltdeck-agent)
  BINARY="$SRC/rust/target/release/cobaltdeck-agent"
fi

install -d -m 755 "$DEST" /var/backups
install -d -m 700 "$DATA" "$ETC"
TMP_CERT=""
trap 'if [[ -n "$TMP_CERT" ]]; then rm -f -- "$TMP_CERT"; fi' EXIT

# Certificado fornecido pelo administrador ou obtido do Master com fingerprint
# obrigatório para impedir que uma conexão interceptada escolha a raiz.
CERT_SOURCE="$CA_CERT"
if [[ -n "$CA_CERT" ]]; then
  if [[ ! -f "$CA_CERT" ]]; then
    echo "Certificado não encontrado: $CA_CERT" >&2
    exit 1
  fi
elif [[ -n "$FINGERPRINT" ]]; then
  AUTHORITY="${MASTER#https://}"
  AUTHORITY="${AUTHORITY%/}"
  if [[ -z "$AUTHORITY" || "$AUTHORITY" == *['/'?'#'@]* ]]; then
    echo "URL do Master inválida: $MASTER" >&2
    exit 2
  fi
  if [[ "$AUTHORITY" == \[* ]]; then
    if [[ "$AUTHORITY" =~ ^\[([0-9A-Fa-f:]+)\](:([0-9]+))?$ ]]; then
      HOST="${BASH_REMATCH[1]}"
      PORT="${BASH_REMATCH[3]:-443}"
    else
      echo "Endereço IPv6 do Master inválido." >&2
      exit 2
    fi
  elif [[ "$AUTHORITY" =~ ^([A-Za-z0-9._-]+)(:([0-9]+))?$ ]]; then
    HOST="${BASH_REMATCH[1]}"
    PORT="${BASH_REMATCH[3]:-443}"
  else
    echo "Hostname/porta do Master inválidos." >&2
    exit 2
  fi
  if (( PORT < 1 || PORT > 65535 )); then
    echo "Porta do Master inválida: $PORT" >&2
    exit 2
  fi
  echo "Obtendo a chave pública de $MASTER para conferir o fingerprint…"
  if [[ "$HOST" == *:* ]]; then CONNECT="[$HOST]:$PORT"; else CONNECT="$HOST:$PORT"; fi
  TMP_CERT="$(mktemp "$ETC/.master-download.XXXXXX")"
  if ! timeout 20 openssl s_client -connect "$CONNECT" -servername "$HOST" -showcerts </dev/null 2>/dev/null \
      | openssl x509 -outform PEM > "$TMP_CERT"; then
    rm -f "$TMP_CERT"
    echo "Não foi possível obter/validar o certificado do Master." >&2
    exit 1
  fi
  CERT_SOURCE="$TMP_CERT"
fi

if [[ -n "$FINGERPRINT" ]]; then
  ACTUAL="$(openssl x509 -in "$CERT_SOURCE" -outform DER 2>/dev/null | sha256sum | awk '{print $1}')"
  EXPECTED="$(printf '%s' "$FINGERPRINT" | tr -d ':' | tr 'A-F' 'a-f')"
  if [[ "$ACTUAL" != "$EXPECTED" ]]; then
    echo "Fingerprint não confere. Esperado $EXPECTED, encontrado $ACTUAL." >&2
    exit 1
  fi
  echo "Fingerprint do Master conferido."
fi
if [[ -n "$CERT_SOURCE" && ! "$CERT_SOURCE" -ef "$MASTER_CERT" ]]; then
  install -m 644 "$CERT_SOURCE" "$MASTER_CERT"
fi
install -m 755 "$BINARY" "$DEST/cobaltdeck-agent"

ARGS=(--master "$MASTER" --node-id "$NODE_ID" --data-dir "$DATA" --key-file "$ETC/agent.key" --once)
if [[ -n "$CA_CERT" || -n "$FINGERPRINT" ]]; then
  ARGS+=(--ca-cert "$MASTER_CERT")
fi
if [[ -n "$FINGERPRINT" ]]; then
  ARGS+=(--fingerprint "$FINGERPRINT")
fi
if [[ $REENROLL -eq 1 ]]; then
  ARGS+=(--reenroll)
fi

echo "Realizando enrollment e primeiro push…"
if [[ -n "$enroll_token" ]]; then
  printf '%s\n' "$enroll_token" | "$DEST/cobaltdeck-agent" "${ARGS[@]}" --enroll-stdin
  unset enroll_token
else
  "$DEST/cobaltdeck-agent" "${ARGS[@]}"
fi

if ! getent group "$USER" >/dev/null 2>&1; then
  groupadd --system "$USER"
fi
if ! id "$USER" >/dev/null 2>&1; then
  useradd --system --gid "$USER" --home-dir "$DATA" --shell /usr/sbin/nologin "$USER"
fi
chown -R "$USER:$USER" "$DATA" "$ETC"
chmod 700 "$DATA" "$ETC"
chmod 600 "$ETC/agent.key" "$DATA/agent.json"

install -m 644 "$SRC/deploy/cobaltdeck-agent.service" /etc/systemd/system/cobaltdeck-agent.service
systemctl daemon-reload
systemctl enable cobaltdeck-agent.service >/dev/null 2>&1
systemctl restart cobaltdeck-agent.service
sleep 1
if ! systemctl is-active --quiet cobaltdeck-agent.service; then
  systemctl --no-pager --full status cobaltdeck-agent.service | sed -n '1,12p' || true
  exit 1
fi
echo "Agent instalado e ativo. Nenhuma porta de entrada foi aberta no Node."
