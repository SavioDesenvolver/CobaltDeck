# CONTEXTO DE TRABALHO — COBALTDECK: MIGRAÇÃO PYTHON → RUST (v2)

Atualizado em 06/12/2026 · substitui o contexto v1 · passe este arquivo para a
IA que vai continuar (junto com `rust/MIGRACAO.md`, que continua sendo o
documento-mestre do plano).

## 1. O QUE MUDOU DESDE A v1

### 1a. Ambiente de desenvolvimento (NOVO disco)
- VM recebeu um disco de 32 GB montado em **`/workspace`** (ext4, fstab
  `UUID=9356f480-8f82-432b-aa1b-a40d181425bc`) + **4 GB de swapfile**
  (`/workspace/.swapfile`) — necessário: 1,9 GB de RAM.
- Projeto agora em **`/workspace/projects/cobaltdeck`** (era
  `/home/savio/Documents/codigos/interface-web`).
- Rust instalado via rustup em `/workspace/toolchains/{cargo,rustup}`, com
  symlinks `/root/.cargo` e `/root/.rustup` — `source ~/.cargo/env` funciona.
- Disco raiz (15 GB) ainda apertado por docker/otrs do usuário — NÃO mexer.

### 1b. Novo recurso: ATUALIZAÇÃO AUTOMÁTICA (commit 86ae366)
Recurso EXCLUSIVO do backend Rust (não existe no Python; não participa da
paridade). Documentado em `rust/MIGRACAO.md` → "Atualização automática".
- `rust/src/update.rs` — checa release/código-fonte no GitHub
  (`SavioDesenvolver/CobaltDeck`), baixa, confere sha256 (sidecar), troca o
  binário atomicamente (backup `cobaltdeck.bak`), atualiza `static/` em
  produção e reinicia sozinho (systemctl ou processo novo + `PANEL_BIND_RETRY`).
- `rust/build.rs` — embute PANEL_GIT_SHA/PANEL_GIT_BRANCH no binário.
- Rotas `/api/update/status|check|apply` (require_user).
- Frontend: seção "Atualizações" em Configurações (app.js, esconde com 404).
- Variáveis: PANEL_UPDATE_REPO, PANEL_UPDATE_BRANCH, PANEL_GITHUB_TOKEN,
  PANEL_UPDATE_API_BASE, PANEL_UPDATE_CODELOAD_BASE, PANEL_CARGO,
  PANEL_SYSTEMD_UNIT, PANEL_NO_RESTART, PANEL_BIND_RETRY.
- Para o auto-update funcionar de verdade é preciso PUBLICAR no GitHub:
  (a) uma release com asset `cobaltdeck-<tag>-linux-x86_64.tar.gz`
  (binário + `static/`), ou (b) dar push da branch `rust` (modo fonte
  compila no servidor que tiver cargo).

## 2. ESTADO ATUAL

Branch local `rust` (NÃO publicada). Commits (do mais recente):
- `86ae366` feat(rust): atualização automática da plataforma pelo GitHub
- `1f8a4a6` feat(rust): Fase 3b(1) — transferências em segundo plano locais
- `0182158` feat(rust): Fase 3a — gerenciador de arquivos local com paridade
- (…resto igual à v1)

Validação corrente: **cargo test 59/59** (48 da migração + 11 do updater) e
**paridade 76/76** (harness rodou limpo nesta VM; venv recriado em
`/tmp/opencode/cobaltdeck-venv` — inclui `httpx` extra; se faltar, instalar
`python3.13-venv` via apt antes de recriar o venv).

## 3. COMO RODAR E VALIDAR (igual à v1, com ajustes)

- `source ~/.cargo/env && cd /workspace/projects/cobaltdeck/rust && cargo build --release`
  (~8 min neste VM; LTO fat + codegen-units=1)
- `cargo test` (rápido, dev profile)
- Paridade: `PANEL_PYTHON=/tmp/opencode/cobaltdeck-venv/bin/python python3 rust/tests/paridade.py`
  - conta oscila 72↔76 (checagens de netproc condicionais à rede)
  - deixa processo órfão às vezes: `ss -ltnp | grep 944` e mate antes de rodar
  - NÃO use `pkill -f "cobaltdeck"` — o padrão casa com o próprio shell e o
    mata ("Killed by SIGKILL"); mate por PID do `ss -ltnp`.
- Subir manualmente: `cd rust && PANEL_DEV_AUTH=dev:dev PANEL_PORT=9443
  PANEL_HOST=127.0.0.1 cargo run --release`
- Atenção a `cargo build` vs `cargo test`: o test NÃO atualiza
  `target/debug/cobaltdeck` — rode `cargo build` antes de E2E com binário.

## 4. O QUE FALTA (em ordem de prioridade) — IGUAL À v1, nada mudou

### 4a. FASE 3b(2): MONTAGENS SMB/FTP (próximo passo — NÃO INICIADA)
Tudo da v1 continua válido (leia app/mounts.py, app/files.py, app/transfers.py
e as rotas em app/main.py 503-562 + MountCreateBody em 327-338). Pontos novos
desta passada de leitura:

- `files.rs`: as funções `list_dir/make_dir/rename_entry/delete_entry` hoje
  NÃO recebem mounts. O Python passa `mounts` para todas e despacha para
  `_ftp_*` quando `is_ftp_path(path)`. Decisão sugerida: adicionar parâmetro
  `mounts: &MountManager` (estilo explícito do codebase) e atualizar as rotas;
  `TransferManager::new(&data, mounts)` como no Python (`TransferManager(mounts)`).
- FTP em Rust: usar crate **`suppaftp`** (features `["rustls"]` para FTPS
  explícito = `prot_p` do Python). **Verificar a API exata lendo o source no
  registry do cargo depois de `cargo fetch`** (mlsd, size, rename, mkd, retr,
  stor podem ter nomes diferentes da v5/v6).
- Parser de fallback LIST: regex `_LIST_LINE_RE` de app/files.py (209-212) —
  portar com o crate regex.
- `get_mime` para FTP: `probe_content=False` e SEM probe de `file` (o Python
  pula o probe para ftp://) — files.rs já tem get_mime(path, probe_content).
- Upload FTP (rota files/upload em main.py 420-445): grava em temp local com
  streaming, depois STOR; erro → 400 (diferente do local que dá 403/404).
- Download/view FTP (`_serve_file` main.py 352-374): baixa para temp
  (`ftp_download_to_temp`), serve, apaga no background → no Rust: baixar para
  temp e servir com ReaderStream + apagar após (task). 404 com `str(exc)`.
- transfers.rs: os comentários "fase 3b" marcam os pontos (basename e junta já
  tratam ftp://!). Faltam: montar_plano ramo FTP (_walk_ftp), garantir_dir FTP
  (mkd por segmento), transferir_arquivo nos 3 modos (local→FTP com STOR +
  ProgressReader, FTP→local com RETR + callback, FTP→FTP via temp com
  progresso dividido on_chunk(n//2) / on_chunk(n - n//2)) e remover_origem FTP
  (_ftp_rm_recursive).
- Paridade: precisa de um servidor FTP local. Sugestão: mini servidor FTP em
  Python puro dentro do harness (~150 linhas: USER/PASS/TYPE/PASV/LIST/MLSD/
  CWD/MKD/RNFR/RNTO/DELE/RMD/STOR/RETR/SIZE/QUIT) para exercitar OS DOIS
  clientes de forma idêntica. SMB sem servidor: validar as mensagens de erro
  (mount.cifs ausente → "O utilitário mount.cifs não está instalado…").
- Frontend usa: POST /api/files/mounts (modal rede), DELETE/POST remount,
  navegação ftp://, placesData.mounts no modal de transferência.

### 4b-4f. IGUAIS À v1
Terminal PTY (4b), Mídias LTO/CD-DVD (4d), TLS rustls (4e), Fase 4 paridade/
benchmark/deploy-install-rust.sh (4f). Regras de ouro (seção 5 da v1) continuam
sendo a LEI. Nova regra 9: endpoints /api/update/* são exclusivos do Rust — o
harness de paridade NÃO os testa.

## 5. PEGADAS NOVAS DESTA SESSÃO

- E2E do updater foi feito com uma API do GitHub simulada
  (`PANEL_UPDATE_API_BASE=http://127.0.0.1:9444` + python http.server falso) —
  técnica útil para re-testar sem publicar release.
- O reinício automático do updater deixa um processo novo órfão do shell —
  matar por PID (lição do pkill acima vale dobrado).
- `md5sum`/I/O com arquivos de 128 MB (binário dev) deu timeouts no shell às
  vezes — preferir comparar por tamanho ou com timeout maior.
- requirements.txt do Python não inclui httpx; o harness atual não usa
  TestClient, então ok — mas se for portar testes pytest, instalar.

## 6. PONTO DE PARTIDA SUGERIDO (v2)

Mesmo da v1 (3b(2)), com o passo a passo:
1. `cargo add suppaftp --features rustls` (ou editar Cargo.toml) + `cargo fetch`
2. Ler o source do suppaftp no registry para cravar a API (mlsd/size/etc.)
3. Criar `rust/src/mounts.rs` (port de app/mounts.py; persistência mounts.json
   com modo 0600; _public_view literal; read_proc_mounts com unescape)
4. Integrar ftp:// em files.rs (assim trocando assinaturas p/ receber mounts)
5. Integrar ftp:// em transfers.rs (walk/ensure_dir/transfer/remove)
6. Rotas em routes.rs: substituir o stub GET files/mounts; POST mounts,
   POST remount, DELETE; upload/download/view FTP; places com mounts
7. Seção de paridade com mini servidor FTP em Python puro
8. cargo test + paridade + MIGRACAO.md + commit "feat(rust): Fase 3b(2) — …"
