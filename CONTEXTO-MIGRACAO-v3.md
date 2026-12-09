# CONTEXTO DE TRABALHO — COBALTDECK: MIGRAÇÃO PYTHON → RUST (v3)

Atualizado em 09/12/2026 (pós-Fase 4) · substitui a v2 · passe este arquivo
para a IA que vai continuar (junto com `rust/MIGRACAO.md`, o documento-mestre).

## 1. ESTADO ATUAL (09/12/2026)

Branch local `rust` (NÃO publicada). Commits (do mais recente):
- (mais recente) `feat(rust): Fase 4 — paridade de testes, benchmark e deploy` + este docs
- `feat(rust): Fase 3e — TLS nativo (rustls)`
- `feat(rust): Fase 3d — mídias LTO/CD-DVD (beta)`
- `feat(rust): Fase 3c — terminal PTY por WebSocket`
- `7e741e5` docs: contexto v3 — estado pós-3b(2)
- `4909998` feat(rust): Fase 3b(2) — montagens SMB/FTP e caminhos ftp://
- `425ec44` fix(rust): verificação minuciosa — races, timeouts, limpeza
- `86ae366` feat(rust): atualização automática pelo GitHub (NOVO recurso)
- (antes: Fase 3b(1) transferências locais, 3a arquivos, 2a/2b coletores, 1 núcleo)

**Fases concluídas**: 1, 2a, 2b, 3a, 3b(1), 3b(2), 3c, 3d, 3e, **4** + auto-update.
**Validação corrente**: cargo test **85/85**, paridade **161/161** (inclui
FTP, terminal com cliente WebSocket em stdlib, energia determinística,
mídias LTO/CD-DVD, HTTPS/WSS com certificado de teste, contrato HTTP — 401 e
cabeçalhos — e erros de roteamento 404/405, estáticos e WS via HTTP), build
release/dev sem warnings. Benchmark e deploy em `rust/BENCHMARK.md`,
`rust/tests/benchmark.py`, `deploy/install-rust.sh`/`painel-rust.service`;
cobertura dos testes pytest em `rust/tests/COBERTURA-TESTES.md`.

O que já funciona sobre o backend Rust (frontend intacto): login/PAM, visão
geral WS, energia, discos/IPMI, rede por processo, arquivos LOCAIS e
**ftp://** (list/mkdir/rename/delete/upload/download/view), montagens
SMB/FTP (criar/remontar/remover), transferências em 2º plano local↔local e
envolvendo **FTP**, **terminal PTY por WebSocket**, **mídias LTO/CD-DVD
(beta)**, **HTTPS/WSS nativo (rustls)** e atualização automática pelo GitHub.

## 2. AMBIENTE

- Projeto: `/workspace/projects/cobaltdeck` (disco de 32 GB em /workspace,
  swap 4,9 GB). Rust 1.100 via rustup em /workspace/toolchains (symlinks
  /root/.cargo e /root/.rustup — `source ~/.cargo/env`).
- venv Python do harness: `/tmp/opencode/cobaltdeck-venv` (tmpfs — REFAZER
  após reboot: `apt install python3.13-venv` se faltar; depois
  `python3 -m venv … && pip install -r requirements.txt httpx`).
- `cargo build` vs `cargo test`: o test NÃO atualiza target/debug/cobaltdeck
  (nem release) — rode `cargo build`/`--release` antes de qualquer E2E.
- Build release: ~5-12 min nesta VM (LTO fat). Paridade:
  `PANEL_PYTHON=/tmp/opencode/cobaltdeck-venv/bin/python python3 rust/tests/paridade.py`
  (o harness espera as portas via TCP por até 60 s — sem `sleep` fixo; matar
  órfãos por PID do `ss -ltnp`, NUNCA pkill com padrão que case com o próprio
  shell).
- Subagentes do harness de IA: sessionID quebrado no resume (parâmetro
  chega truncado) — worktrees com trabalho parcial exigem reconciliação
  manual (foi o que aconteceu na 3b(2); resultado final ficou bom).

## 3. O QUE FALTA (ordem de prioridade)

### 3a. FASE 3c — CONCLUÍDA (08/12/2026)
`rust/src/terminal.rs` + `/ws/terminal`: `posix_openpt` + `fork`/`execve`,
shell de login, `setsid`/`TIOCSCTTY`/`dup2`, troca para o UID/GID da sessão,
poll de 250 ms, clamp de resize e o protocolo JSON do frontend. Sem sessão ou
origem errada → **403** (como o `close(4401)` antes do `accept()` do
Starlette; alinhado também no `/ws/metrics`). Detalhes/validação em
`rust/MIGRACAO.md`.

### 3b. FASE 3d — MÍDIAS LTO/CD-DVD (beta) — CONCLUÍDA (09/12/2026)
`rust/src/media.rs` + rotas `/api/media/*`: parsers (`mt status`, cdrom,
udev, `tar -tv`), descoberta de fitas/ópticos com fixture
`PANEL_MOCK_MEDIA`, controles síncronos e `MediaManager` (2 workers, lock
por dispositivo, `media_jobs.json`, cancelamento SIGTERM, logs/limites) e
gate `beta_media_drives` (403/422/400/404 exatos). Detalhes/validação em
`rust/MIGRACAO.md`.

### 3c. FASE 3e — TLS NATIVO (rustls) — CONCLUÍDA (09/12/2026)
`axum-server` + rustls (ring, mesma versão do FTP) com
`PANEL_TLS_CERT`/`PANEL_TLS_KEY` (padrões `/etc/painel/tls/{cert,key}.pem`);
HTTPS só quando os DOIS arquivos existem (mesma regra do `run.py`), senão
HTTP puro. ALPN só `http/1.1` (uvicorn não fala HTTP/2) sem `http1_only`
(preserva upgrade de WebSocket) e shutdown gracioso de 5 s. Cookie `Secure`
por `request.url.scheme == "https"` OU `x-forwarded-proto: https`.
Respostas `text/*` recebem `; charset=utf-8` como o Starlette. Detalhes e
validação (136/136, seção `tls`) em `rust/MIGRACAO.md`.

### 3d. FASE 4 — PARIDADE E ENTREGA — CONCLUÍDA (09/12/2026)
- Cobertura dos testes pytest mapeada em `rust/tests/COBERTURA-TESTES.md`;
  checagens de contrato HTTP (401/cabeçalhos) e de roteamento (404/405,
  estáticos e WS via HTTP) elevam a paridade a **161/161**.
- Benchmark em `rust/tests/benchmark.py` + resultados em `rust/BENCHMARK.md`
  (`/api/processes` 156,5 → 3,8 ms; RSS 53,4 → 14,5 MB; 10 WS).
- `deploy/install-rust.sh` (build ou `--no-build`, deps de runtime sem
  Python, backup dos dados, certificado/env iguais) instala
  `deploy/painel-rust.service` como `painel.service`; `/var/lib/painel` é
  reutilizado sem conversão. Detalhes/validação em `rust/MIGRACAO.md`.

## 4. REGRAS DE OURO (valem todas as da v1)

1. Paridade de contrato é a lei (JSON, erros em português, códigos HTTP,
   quirks). Divergência = bug de migração, não "melhoria".
2. Erros de OS no formato `str(OSError)` via files::py_os_error.
3. round() do Python é half-to-even (round_digits/round_int já existem).
4. Frontend NUNCA muda na migração.
5. Cada fase: implementar → cargo test → seção no paridade.py →
   MIGRACAO.md → commit "feat(rust): Fase X — …".
6. Endpoints /api/update/* são exclusivos do Rust (não testar na paridade).
7. Cada operação FTP abre/fecha a própria sessão (open_ftp por operação).
8. Cancelamento cooperativo em FTP preserva o status "cancelled" (ver
   cancelavel/ftp_resultado em transfers.rs).

## 5. PONTOS DE PARTIDA — ENTREGA/VERIFICAÇÃO (pós-Fase 4)

A migração funcional está concluída; o que resta é a entrega real fora do
ambiente de desenvolvimento:

1. O `deploy/install-rust.sh` e o `painel.service` foram validados só com
   `bash -n` — `systemctl`/`apt-get`/criação de certificado não rodam neste
   ambiente. Testar num Debian 13 limpo (ou VM) antes de publicar.
2. Conferir o serviço systemd com TLS real (`PANEL_TLS_CERT`/`PANEL_TLS_KEY`)
   e o backup automático em `/var/backups/painel-pre-rust-*.tar.gz`.
3. O benchmark (`rust/BENCHMARK.md`) é de VM compartilhada: números são ordem
   de grandeza, não SLA. Repetir no hardware alvo se for usar como referência.
4. Rodar `cargo test`, `cargo build --release` e a paridade completa antes de
   qualquer commit/publicação; a paridade total é **161/161**.
5. Manter o frontend intacto e as mesmas variáveis de ambiente.
