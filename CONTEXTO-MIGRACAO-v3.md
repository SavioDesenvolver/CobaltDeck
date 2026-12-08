# CONTEXTO DE TRABALHO — COBALTDECK: MIGRAÇÃO PYTHON → RUST (v3)

Atualizado em 08/12/2026 · substitui a v2 · passe este arquivo para a IA que
vai continuar (junto com `rust/MIGRACAO.md`, o documento-mestre).

## 1. ESTADO ATUAL (08/12/2026)

Branch local `rust` (NÃO publicada). Commits (do mais recente):
- `4909998` feat(rust): Fase 3b(2) — montagens SMB/FTP e caminhos ftp://
- `425ec44` fix(rust): verificação minuciosa — races, timeouts, limpeza
- `15d1b1d` docs: contexto v2
- `86ae366` feat(rust): atualização automática pelo GitHub (NOVO recurso)
- (antes: Fase 3b(1) transferências locais, 3a arquivos, 2a/2b coletores, 1 núcleo)

**Fases concluídas**: 1, 2a, 2b, 3a, 3b(1), 3b(2) + recurso de auto-update.
**Validação corrente**: cargo test **69/69**, paridade **95/95** (inclui a
seção FTP com servidor de teste próprio), build release/dev sem warnings.

O que já funciona sobre o backend Rust (frontend intacto): login/PAM, visão
geral WS, energia, discos/IPMI, rede por processo, arquivos LOCAIS e
**ftp://** (list/mkdir/rename/delete/upload/download/view), montagens
SMB/FTP (criar/remontar/remover), transferências em 2º plano local↔local e
envolvendo **FTP**, atualização automática pelo GitHub.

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
  (sleep inicial de 3,5 s às vezes perde a corrida de startup — só re-rodar;
  matar órfãos por PID do `ss -ltnp`, NUNCA pkill com padrão que case com o
  próprio shell).
- Subagentes do harness de IA: sessionID quebrado no resume (parâmetro
  chega truncado) — worktrees com trabalho parcial exigem reconciliação
  manual (foi o que aconteceu na 3b(2); resultado final ficou bom).

## 3. O QUE FALTA (ordem de prioridade)

### 3a. FASE 3c — TERMINAL PTY POR WEBSOCKET (próximo passo)
Port de `app/terminal.py` (171 linhas) → rota /ws/terminal.
- Python usa pty+termios+select; abre PTY do shell do usuário autenticado
  (UID/GID corretos; _pick_shell: pw_shell → /bin/bash → /bin/sh → /bin/sh).
- Frontend conecta em ws/terminal com mensagens JSON (protocolo exato em
  app/terminal.py e o cliente em static/js/app.js por "ws/terminal").
- Sugestão Rust: `portable-pty` ou `libc::openpty` + tokio; setuid/setgid via
  libc (painel roda como root/CAP_SETUID; no dev usar PANEL_DEV_AUTH).
- Revogação de sessão no WS (o /ws/metrics usa código 4401 — veja ws.rs).

### 3b. FASE 3d — MÍDIAS LTO/CD-DVD (beta)
Port de `app/media.py` (1170 linhas) → rotas /api/media/*. Bloqueada por
settings.beta_media_drives (require_beta_media em app/main.py — 403/422).
Parsers de mt/st/udev/cdrom, MediaManager de jobs com locks por dispositivo.

### 3c. FASE 3e — TLS NATIVO (rustls) no servidor HTTP
Hoje avisa "TLS ainda não implementado"; usar axum-server/rustls com
PANEL_TLS_CERT/PANEL_TLS_KEY.

### 3d. FASE 4 — PARIDADE E ENTREGA
- Testes pytest de tests/ do Python (portar ou cobrir no harness)
- Benchmark (memória sob 10 clientes WS, latência)
- deploy/install-rust.sh, unit systemd, migração de dados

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

## 5. PONTOS DE PARTIDA — 3c (Terminal PTY)

1. Ler app/terminal.py e o cliente em static/js/app.js ("ws/terminal").
2. Estender rust/src/ws.rs (padrão de checagem de origem/sessão 4401).
3. portable-pty OU libc::openpty + tokio::process; setuid/setgid via libc
   (checar getgrouplist/PANEL_ALLOWED_GROUPS como o auth.rs já faz).
4. Cargo.toml: `portable-pty = "0.8"` (avaliar) — testar E2E com o
   frontend real e com wscat-like em Python (websocket-client no venv).
5. Paridade: protocolo JSON do terminal (connect/input/resize/output/exit) —
   comparar campo a campo entre os backends (texto do shell difere por
   PS1; comparar estrutura, não conteúdo).
