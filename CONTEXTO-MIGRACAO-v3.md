# CONTEXTO DE TRABALHO — COBALTDECK: MIGRAÇÃO PYTHON → RUST (v3)

Atualizado em 09/12/2026 (pós-Fase 3d) · substitui a v2 · passe este arquivo
para a IA que vai continuar (junto com `rust/MIGRACAO.md`, o documento-mestre).

## 1. ESTADO ATUAL (09/12/2026)

Branch local `rust` (NÃO publicada). Commits (do mais recente):
- (mais recente) `feat(rust): Fase 3d — mídias LTO/CD-DVD (beta)` + este docs
- `feat(rust): Fase 3c — terminal PTY por WebSocket`
- `7e741e5` docs: contexto v3 — estado pós-3b(2)
- `4909998` feat(rust): Fase 3b(2) — montagens SMB/FTP e caminhos ftp://
- `425ec44` fix(rust): verificação minuciosa — races, timeouts, limpeza
- `86ae366` feat(rust): atualização automática pelo GitHub (NOVO recurso)
- (antes: Fase 3b(1) transferências locais, 3a arquivos, 2a/2b coletores, 1 núcleo)

**Fases concluídas**: 1, 2a, 2b, 3a, 3b(1), 3b(2), 3c, **3d** + auto-update.
**Validação corrente**: cargo test **85/85**, paridade **128/128** (inclui
FTP, terminal com cliente WebSocket em stdlib, energia determinística e
mídias LTO/CD-DVD), build release/dev sem warnings.

O que já funciona sobre o backend Rust (frontend intacto): login/PAM, visão
geral WS, energia, discos/IPMI, rede por processo, arquivos LOCAIS e
**ftp://** (list/mkdir/rename/delete/upload/download/view), montagens
SMB/FTP (criar/remontar/remover), transferências em 2º plano local↔local e
envolvendo **FTP**, **terminal PTY por WebSocket**, **mídias LTO/CD-DVD
(beta)** e atualização automática pelo GitHub.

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

### 3c. FASE 3e — TLS NATIVO (rustls) no servidor HTTP — PRÓXIMO PASSO
Hoje avisa "TLS ainda não implementado"; usar axum-server/rustls com
PANEL_TLS_CERT/PANEL_TLS_KEY (mesmas variáveis do Python). Alternativa: o
Cargo já traz rustls/tokio-rustls como dependências transitivas (FTP), então
evitar duplicar versões.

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

## 5. PONTOS DE PARTIDA — 3e (TLS nativo)

1. Ler a inicialização em `rust/src/main.rs` (aviso de TLS nas linhas finais)
   e as variáveis `PANEL_TLS_CERT`/`PANEL_TLS_KEY` do Python (`app/main.py`
   ou `run.py`); os nomes e a semântica devem ser idênticos.
2. Escolher axum-server com rustls ou montar `tokio-rustls` manualmente,
   reutilizando a versão de rustls já puxada pelo suppaftp (evitar duas
   versões no grafo).
3. Subir HTTP quando não houver cert/key; com ambos, servir HTTPS e manter
   o mesmo fallback/erro do Python quando só um estiver definido.
4. Manter o frontend intacto; o cookie `Secure` já é decidido por
   `x-forwarded-proto` (não muda).
5. Paridade: iniciar os dois backends com um certificado de teste e comparar
   status/corpo das rotas; validar também o handshake WS sobre TLS.
6. Depois da 3e vem a Fase 4: portar/cobrir `tests/` do pytest, benchmark,
   `deploy/install-rust.sh`, unit systemd e migração de dados.
