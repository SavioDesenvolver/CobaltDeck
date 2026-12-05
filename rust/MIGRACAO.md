# Migração do backend para Rust

Branch **local** `rust` — **não publicada no GitHub**. O frontend não muda: ele
fala JSON/WebSocket com o backend, e o backend Rust replica os mesmos
contratos. O servidor Rust serve o `static/` existente sem alterações.

## Por quê

Medido nesta máquina (mesma carga, amostrador a 1 s + processos):

| Backend | RSS | Binário |
|---|---|---|
| Python (FastAPI + uvicorn + psutil) | ~55 MB | venv + ~80 MB de dependências |
| **Rust (axum + tokio + sysinfo)** | **~20 MB** | **2,1 MB** (release, LTO fat, strip) |

## Fases

### ✅ Fase 1 — núcleo (esta branch)

- [x] Servidor axum/tokio, headers de segurança idênticos (CSP, X-Frame-Options…)
- [x] Auth: sessões em memória (cookie `painel_session`, TTL 12 h), rate-limit
      5 erros → 60 s por IP, `PANEL_DEV_AUTH` (PAM real na Fase 2)
- [x] `GET /api/system` (sysinfo: SO, kernel, CPU, RAM, boot)
- [x] `GET /api/processes` (janela de CPU de 1 s, igual ao psutil)
- [x] `/ws/metrics`: `hello` + 300 pontos de histórico + `sample` ao vivo,
      revogação de sessão com código 4401, checagem de origem
- [x] Amostrador 1 s: CPU por núcleo, RAM/swap, rede por interface física
      (taxa/s), I/O de disco via `/proc/diskstats`, temperaturas, load, watt
      com cascata **IPMI → RAPL → hwmon → bateria → estimativa** (leitor IPMI
      em tarefa própria a cada 5 s)
- [x] Contador de energia completo (port de `app/energy.py`): baldes horários
      JSONL + current.json, tarifa por balde, poda de 2 anos, agregações
      dia/semana/mês/ano, perfil por hora do dia, testes de paridade (5 testes)
- [x] Settings/preferências: mesmos arquivos `settings.json`/`users.json` e
      mesmas validações do Python
- [x] `data_dir()` com fallback e variáveis de ambiente idênticas

### Fase 2 — coletores pesados (completa)

- [x] **PAM real** via `dlopen("libpam.so.0")` em runtime (sem crate/headers —
      funciona em qualquer máquina; se a lib não existir, recusa como o Python
      sem python-pam). Checagem de grupos via `getgrouplist` com
      `PANEL_ALLOWED_GROUPS`; login fora dos grupos → 403 como no Python.
- [x] **IPMI completo** (`ipmi.rs`): parsers `mc info`/`dcmi`/`sensor`,
      categorização e normalização de status, agrupamento de PSUs, histórico de
      300 pontos, loop de coleta a 2,5 s com cache TTL 2 s, controle de
      ventoinha (perfis Dell/Supermicro/Intel/ASRock/hwmon PWM) com estado
      persistido e `PANEL_MOCK_IPMI`. Rotas `/api/ipmi` e `/api/ipmi/fan` com
      a mesma semântica de erro 422/400.
- [x] **Discos** (`disks.rs`): flatten da árvore do lsblk, classificação
      (NVMe/SSD/HDD/USB/virtual), uso por montagem via `statvfs`, mdadm
      (`/proc/mdstat`), ZFS (`zpool list/status -j` + `zfs list`), Btrfs
      multidisco, LVM multi-disco, SMART em thread própria (600 s) e
      temperatura hwmon. `PANEL_MOCK_DISKS` suportado. `build_inventory` pura.
- [x] **Rede por processo** (`netproc.rs`): parser de `ss -tinp` (blocos
      contínuos, owners, bytes), taxas por conexão entre leituras, agregação
      por PID com destinos, DNS reverso em background (`getnameinfo`, cache,
      máx. 40 pendentes, 4 workers), fallback `/proc/net/tcp` sem taxas.
- [x] Rotas `/api/disks` e `/api/network/processes`

### Validação da Fase 2

- cargo test: **36/36**
- harness de paridade: **43/43 checagens** — IPMI campo a campo, `/api/disks`
  idêntico com fixture igual nos dois backends, netproc estrutural (rates,
  tool, chaves de linha/destino)
- PAM validado por HTTP (recusas corretas; libpam por dlopen sem crash)

### Fase 3 — recursos de interação

- [x] **3a — Gerenciador de arquivos local** (`files.rs`): browse com stat
      completo (dono/grupo/mode/mime), ordenação pastas-primeiro +
      nome.minúsculas, mkdir/rename/delete (recursivo, raiz protegida),
      upload multipart em streaming com chown para o usuário, download/view
      em streaming com Content-Disposition, `/api/files/places` (home, pools
      e pontos de montagem fora de pools, excluindo / e /boot*). Mime por
      extensão + probe com `file`. FTP/SMB entram na 3b com o MountManager.
- [x] **3b(1) — Transferências em segundo plano locais** (`transfers.rs`):
      copy/move local↔local (inclui caminhos SMB montados) com fila de 2
      workers, mudança instantânea por `rename` no mesmo dispositivo,
      planejamento recursivo com contagem de bytes (walk igual ao `os.walk`:
      symlinks de diretório viram pasta vazia, erros de leitura engolidos),
      `copystat` (mode + mtimes), progresso com taxa a cada 0,4 s,
      cancelamento cooperativo por chunk e persistência em
      `transfers.json` (jobs interrompidos viram erro ao reiniciar). Rotas
      `/api/transfers` (GET/POST/DELETE), `/api/transfers/{id}/cancel` e
      `/api/files/move` + `/api/files/copy` com os mesmos códigos 422/400/404
      e mensagens do Python (inclusive `str(OSError)` no formato
      `[Errno N] msg: 'caminho'`, agora também em files.rs).
- [ ] **3b(2) — Montagens SMB/FTP**: `mount.cifs`, FTP/FTPS nativo, caminhos
      `ftp://<id>/...` integrados ao gerenciador e às transferências
- [ ] Terminal PTY por WebSocket (crate `portable-pty` ou `libc::openpty`)
- [ ] Mídias LTO/CD-DVD (beta) e TLS nativo (rustls)

### Validação da Fase 3b(1) (05/12/2026)

- **cargo test**: 48/48 — novos testes de transferências: validações do
  enqueue com as mesmas mensagens, cópia recursiva com contagens
  (bytes/arquivos), copystat preservando mtime e modo, move instantâneo com
  o `current_file` retido (quirk do Python), erros do worker ("Já existe 'x'
  no destino.", "…para dentro dela mesma.", "Origem não encontrada: …"),
  cancelamento com fila, reload marcando "Interrompida pelo reinício do
  servidor." e `str(OSError)` no formato do Python.
- **Paridade Python ↔ Rust**: 76/76 checagens — nova seção de transferências
  executa a mesma sequência nos dois backends: copy de pasta recursiva
  (snapshot do enqueue, job final com contagens/taxa zeradas e árvore
  destino com md5/mode/mtime), move no mesmo dispositivo (instantâneo,
  origem removida, `bytes_total=0`), erros síncronos (422×3), 400 do
  `/api/files/move` ("A origem e o destino são os mesmos."), erro de worker
  (pasta para dentro dela mesma), cancelamento de cópia de 128 MiB (status
  final "cancelled" nos dois), 404 de cancelamento inexistente, limpeza
  (DELETE) e lista vazia após a limpeza.
- **Frontend**: os fluxos copiar/colar, "mover para…" e a fila de
  transferências da aba Arquivos passam a funcionar sobre o backend Rust
  (progresso, velocidade e cancelamento inclusive).

### Fase 4 — paridade e entrega

- [ ] Paridade de testes com `tests/` do Python
- [ ] Benchmark comparativo (memória sob 10 clientes WS, latência das rotas)
- [ ] `deploy/install-rust.sh`, unit systemd e migração de dados existentes

### Validação da Fase 3a (05/12/2026)

- **cargo test**: 42/42 — inclui nomes de entrada, mime por extensão/probe,
  ordenação da listagem, erros de listagem, mkdir/rename/delete com proteção
  da raiz e `/api/files/places` a partir do inventário.
- **Paridade Python ↔ Rust**: 60/60 checagens — nova seção de arquivos roda a
  MESMA sequência de operações nos dois backends sobre o mesmo diretório
  (list vazia, mkdir, mkdir duplicada, rename, nome inválido, upload multipart,
  list após upload, download com bytes/Content-Disposition/Content-Type, view,
  download inexistente, delete de arquivo/pasta/raiz, list final) + `places`
  com pools do mock.
- **E2E no navegador** (frontend intacto sobre o backend Rust): aba Arquivos
  navegando, criação de pasta, upload com progresso, visualização e exclusão.

## Rodar (Fase 1)

```bash
cd rust
PANEL_DEV_AUTH=usuario:senha PANEL_PORT=9443 PANEL_HOST=127.0.0.1 \
  cargo run --release
# abre http://127.0.0.1:9443 — o mesmo frontend, agora servido pelo Rust
```

Testes: `cargo test` (19 testes) e paridade contra o backend Python:
`python3 rust/tests/paridade.py` (19 checagens; exige o venv do Python em
`PANEL_PYTHON`, padrão `/tmp/opencode/cobaltdeck-venv/bin/python`).

## Resultado da validação da Fase 1 (03/12/2026)

- **cargo test**: 19/19 — sessões/throttle, validações de settings (mensagens
  iguais ao Python), preferências, integração do contador, persistência,
  lacunas, poda de retenção, agregações dia/semana/mês/ano e perfil 24 h.
- **Paridade Python ↔ Rust** (`tests/paridade.py`, mesmos dados semeados):
  19/19 checagens — `/api/system` e `/api/settings` idênticos byte a byte,
  `energy/history` (day/week/month/year) e `profile` idênticos (exceto a hora
  corrente, que recebe integração ao vivo em cada servidor), erros 422 no
  mesmo formato Pydantic, 401, rate-limit 429, formato de `/api/processes`,
  logout revogando sessão.
- **E2E no navegador** (frontend intacto sobre o backend Rust): login, Visão
  geral com WS ao vivo (núcleos, temperatura, watts), aba Energia com os dados
  semeados, Configurações funcionando; abas ainda não migradas (Discos,
  Arquivos, IPMI, Terminal) degradam com JSON 404 sem travar o painel.
- **Estabilidade**: 8 clientes WebSocket simultâneos por 45 s — 48/48 amostras
  recebidas por cliente, RSS estável em ~20 MB (Python de referência: ~55 MB).
- **Bugs de migração pegos pelos testes e corrigidos**: (1) balde criado só em
  `current` e não no mapa de baldes; (2) `Settings::update` mutava estado antes
  da validação cruzada; (3) `set_accent` com deadlock (lock retido ao chamar
  `get`); (4) `h` de baldes gravados pelo Python em float não era lido; (5)
  arredondamento diferente do `round()` do Python (half-to-even) e casas
  decimais do perfil (5, não 4).

## Observações de desenho

- `Sample` (metrics.rs) e os endpoints de energia produzem exatamente o mesmo
  JSON do backend Python — qualquer divergência é bug de migração.
- O amostrador mantém um `sysinfo::System` próprio (CPU/RAM/rede) e um
  compartilhado para processos (`Arc<Mutex<System>>`), atualizado a cada 1 s;
  `/api/processes` só lê, sem custo de refresh na request.
- O contador de energia guarda o preço do kWh em cada balde: mudar a tarifa
  não reescreve o histórico (mesma semântica do Python).
