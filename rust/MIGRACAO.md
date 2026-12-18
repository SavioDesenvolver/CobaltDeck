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
      em tarefa própria a cada 5 s). Falhas transitórias e amostras curtas do
      RAPL reaproveitam a última medida; a estimativa pela CPU só é usada
      quando não há sensor real presente.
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
- [x] **3b(2) — Montagens SMB/FTP** (`mounts.rs` + ramos em files/transfers):
      MountManager persistido em `mounts.json` (0600, interoperável), SMB via
      `mount.cifs` com credentials 0600 + umount no remove, FTP/FTPS nativo
      via suppaftp (rustls; `prot_p` ↔ canal de dados seguro; timeout de
      socket 15 s em todas as operações, como `ftp.connect(timeout=15)`)
      com caminhos virtuais `ftp://<id>/...` integrados ao gerenciador
      (list MLSD com fallback LIST, mkdir/rename/delete recursivo,
      download/view via temporário, upload com STOR) e às transferências
      (FTP→local, local→FTP e FTP↔FTP via temp com o progresso dividido
      n//2 / n - n//2). Rotas `/api/files/mounts` (GET/POST), remount e
      DELETE com os mesmos códigos do Python (422/400/404). `places` passa a
      incluir os mounts.
- [x] **3c — Terminal PTY por WebSocket** (`terminal.rs` + `/ws/terminal`):
      `posix_openpt` + `fork`/`execve` com shell de login (`-bash`), `setsid`
      + `TIOCSCTTY` + `dup2`, `setgroups`/`setgid`/`setuid` para o usuário da
      sessão e ambiente idêntico ao Python (HOME/USER/LOGNAME/SHELL/TERM/
      COLORTERM/LANG/PATH). Leitura do mestre numa thread bloqueante com poll
      de 250 ms (como o `select(timeout=0.25)`) e escrita/`TIOCSWINSZ` (clamp
      10..500 × 4..200). Protocolo JSON `{t:"d"}`, `{t:"resize"}`,
      `{t:"exit",code}`, `{t:"err"}` (o `ping` é ignorado, como no Python).
      Handshake sem sessão/origem errada → 403, igual ao
      `websocket.close(4401)` antes do `accept()` do Starlette (aplicado
      também ao `/ws/metrics`, que antes devolvia 401).
- [x] **3d — Mídias LTO/CD-DVD (beta)** (`media.rs` + rotas `/api/media/*`):
      parsers de `mt status`, `/proc/sys/dev/cdrom/info`, udev e listagem
      `tar -tv`; descoberta de fitas (`/sys/class/scsi_tape`) e ópticos
      (`lsblk` + udev), com fixture `PANEL_MOCK_MEDIA`; controles síncronos
      (montar/desmontar/ejetar/fechar bandeja e status LTO) e
      `MediaManager` com 2 workers, um lock por dispositivo, persistência em
      `media_jobs.json` (jobs `queued`/`running` viram erro no reinício,
      últimos 60; lista limitada a 30; logs 60×300), cancelamento por
      SIGTERM e os mesmos 422/400/404. Gate beta `beta_media_drives` → 403
      com a mensagem exata do Python.
- [x] **3e — TLS nativo (rustls)** (`main.rs` + `axum-server`): HTTPS com
      `PANEL_TLS_CERT`/`PANEL_TLS_KEY` (padrões `/etc/painel/tls/{cert,key}.pem`)
      e a mesma regra do `run.py` — só ativa quando os DOIS arquivos existem,
      senão HTTP puro com o aviso equivalente. ALPN só `http/1.1` (o uvicorn
      não fala HTTP/2) e modo automático do hyper (preserva upgrade de
      WebSocket); encerramento gracioso de 5 s. Cookie `Secure` decidido por
      `request.url.scheme == "https"` OU `x-forwarded-proto: https` (flag
      `tls` no estado). Respostas `text/*` ganham `; charset=utf-8`, como o
      Starlette/FastAPI (arquivos estáticos e download/view).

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

### Validação da Fase 3b(2) (07/12/2026)

- **cargo test**: 69/69 — testes novos: slugify/URI/parse de MLSD e LIST
  (réplica do ftplib e da `_LIST_LINE_RE`), persistência e `_public_view` do
  mounts.json (usuario vazio → anonymous, source ftps://, mounted), falha de
  conexão do add_ftp ("Falha ao conectar no FTP host:porta: …") sem salvar,
  validações do add_smb sem mount.cifs, unidade systemd do cgroup,
  find_binary do pacote de release e correção do last_check obsoleto.
- **Paridade Python ↔ Rust**: **95/95 checagens** — nova seção FTP exercita
  os DOIS backends contra o mesmo servidor FTP de teste (mini servidor em
  Python puro, `rust/tests/ftp_servidor_teste.py`, com MLSD/LIST/PASV/STOR/
  RETR/etc.): criação do mount (POST /api/files/mounts), listagem, mkdir,
  upload multipart para ftp://, download/view com mesmos bytes e headers,
  rename, delete de arquivo e pasta recursivo, transferências FTP→local e
  local→FTP (jobs done com mesmos files/bytes e árvores idênticas) e
  DELETE do mount.
- **E2E no navegador**: os fluxos da aba Arquivos sobre caminhos ftp://
  (modal de rede, navegação ftp://<id>/, upload/download, fila de
  transferências com origem/destino FTP) passam a funcionar sobre o backend
  Rust.
- **Limitação consciente**: o FTPS usa rustls com validação de certificado
  por webpki-roots (paridade com o FTP_TLS padrão do Python); falha de
  `cwd(base_path)` no add_ftp devolve 400 (o Python deixaria vazar
  error_perm → 500); o temporário de download/view FTP é limpo por um
  varredor de 60 s (o Python apaga no fim da resposta — invisível ao
  usuário).

### Validação da Fase 3c (08/12/2026)

- **cargo test**: 75/75 — novos testes do terminal: escolha de shell
  (passwd → /bin/bash → /bin/sh), overrides de ambiente idênticos ao Python,
  clamp de resize, lookup de usuário, cadeado de escrita × fechamento e
  **E2E real de PTY** (sobe `/bin/sh`, escreve `echo MARCADOR…`/`exit 7`,
  confere a saída e o código de saída; pula em ambientes sem root).
- **E2E no WebSocket** (root, shell de login): `resize` + `echo` + `exit 3`
  produzem a saída do shell e `{t:"exit","code":3}`; usuário inexistente
  devolve exatamente `Usuário 'dev' não encontrado.` nos dois backends;
  handshake sem sessão → 403 nos dois (o Rust devolvia 401).
- **Paridade Python ↔ Rust**: **100/100 checagens**. Nova seção `terminal` com
  um cliente WebSocket em stdlib (sem dependência extra) valida o contrato:
  handshake 101 com sessão, mesma mensagem `err` para usuário inexistente e
  403 sem sessão. O seed de energia agora grava também `energy_current.json`
  (balde da hora corrente), para os dois backends abrirem o dia atual de forma
  idêntica; sem ele, a primeira integração ao vivo substitui o balde semeado
  em um backend antes do outro (quirk do Python) e dias/totais divergem
  conforme o instante da consulta.
- **Segurança**: o PTY roda como o usuário da sessão (o painel é root e faz
  `setgroups`/`setgid`/`setuid` no filho); entre `fork` e `execve` só usamos
  chamadas async-signal-safe com ponteiros pré-calculados (nenhuma alocação
  no filho), o padrão seguro em processo multithread. Um cadeado ordena
  escrita/redimensionamento × fechamento do mestre, para não escrever num fd
  já fechado e reutilizado por outra thread depois do EOF.

### Validação da Fase 3d (09/12/2026)

- **cargo test**: 85/85 — 10 novos testes de mídias: validação de
  dispositivos, parsers (`mt`/cdrom/udev/tar), membros de fita e limites de
  bloco/velocidade com a coerção lax do Pydantic, rótulo de volume seguro,
  escape de nome com hífen no `tar`, flags seguras de extração, cópia de
  ISO exclusiva (`xb`: não sobrescreve e remove o parcial em erro) e a
  drenagem paralela de stdout/stderr (saída maior que o buffer do pipe não
  trava até o timeout).
- **Paridade Python ↔ Rust**: **128/128 checagens**. Nova seção `media`
  habilita o beta nos dois backends e compara: gate 403, inventário com
  `PANEL_MOCK_MEDIA` idêntico, lista vazia, 404 de job/cancelamento e 19
  validações determinísticas (dispositivo/ação inválidos, fator de bloco
  0/bool, destino inexistente, membro inseguro, modo/sem fontes, nome de ISO
  inválido, velocidade fora da faixa, ISO ausente), além do
  `DELETE /api/media/jobs`. O caso `block_factor: true` revelou que o
  Pydantic converte `true→1` antes da validação — a coerção lax (bool, `"8"`,
  `8.0`) foi replicada; `8.7`, `"8.5"` e `"1e3"` continuam 422. Como esse
  caso enfileira um job real, o harness compara só o contrato estável do
  enfileiramento (`kind`/`device`/`label`/`user`/`params`), ignorando
  id/carimbos/status/logs voláteis.
- **Frontend**: a aba Mídias (inventário, montar/ejetar, leitura/gravação de
  fita, ISO e arquivos em CD/DVD, fila com progresso/cancelamento) passa a
  funcionar sobre o backend Rust sem mudanças em `static/`.
- **Limitação consciente**: sem hardware/fixtures de processo, o harness não
  executa jobs reais de fita/CD; comandos e fluxo são cobertos pelos testes
  unitários (inclusive a cópia de ISO) e o worker usa exatamente as mesmas
  linhas de comando do Python.

### Validação da Fase 3e (09/12/2026)

- **cargo test**: 85/85 (sem novos testes unitários: TLS exige certificado e
  loopback; o caminho completo é exercitado no harness de paridade).
- **Paridade Python ↔ Rust**: **136/136 checagens**. A seção `tls` sobe um
  SEGUNDO par de backends com um certificado autoassinado (gerado via
  `openssl`, aceito sem verificação) e compara: `/api/me` sem sessão (401),
  login com cookie `Secure`, `/api/me` autenticado, `GET /` (status e
  Content-Type com charset) e o handshake WSS do `/ws/terminal` (101 +
  mensagem de usuário inexistente), além do 403 sem sessão. O caminho HTTP
  puro continua coberto pelo par principal (sem certificado).
- **Frontend**: o mesmo `static/` funciona sobre HTTPS/WSS sem alterações;
  o cookie de sessão passa a sair com `Secure` quando servido por TLS.
- **Limitação consciente**: o certificado de teste é autoassinado e o cliente
  do harness desabilita a verificação; validação de cadeia real fica a cargo
  do navegador/sistema, como no Python.

### Fase 4 — paridade e entrega

- [x] **Paridade de testes com `tests/` do Python**: `rust/tests/COBERTURA-TESTES.md`
      mapeia cada teste pytest para o teste unitário Rust ou checagem do
      harness; três checagens novas fecham lacunas de contrato HTTP (401 nos
      mesmos endpoints protegidos, cabeçalhos de segurança do `/` e de `/api`,
      incluindo `Cache-Control: no-store`).
- [x] **Benchmark comparativo**: `rust/tests/benchmark.py` mede latência
      (mediana/p95), RSS em repouso e com 10 clientes WS. Resultados em
      `rust/BENCHMARK.md` (ex.: `/api/processes` ≈175 ms → ≈9 ms; RSS
      53,2 MB → 14,6 MB).
- [x] **Deploy/instalação**: `deploy/install-rust.sh` (build ou binário pronto,
      dependências de runtime sem Python, certificado e `painel.env` iguais)
      instala `deploy/painel-rust.service` como o mesmo unit `painel.service`
      apontando para `/opt/painel/cobaltdeck` com `PANEL_STATIC_DIR`.
      O instalador também garante o Rust: se não houver toolchain ≥ 1.88, baixa
      a stable via rustup em `/opt/rust` (`--no-rust` desativa) e grava
      `PANEL_CARGO`/`CARGO_HOME`/`RUSTUP_HOME` no `painel.env` para o auto
      update compilar em segundo plano sob systemd.
- [x] **Migração de dados**: `/var/lib/painel` é reutilizado sem conversão
      (`settings.json`, `users.json`, `energy_history.jsonl`,
      `energy_current.json`, `transfers.json`, `media_jobs.json`, `mounts.json`
      têm os mesmos nomes/formatos); o instalador para o serviço antigo e cria
      backup em `/var/backups/painel-pre-rust-*.tar.gz` antes da troca.

### Validação da Fase 4 (09/12/2026)

- **cargo test**: 85/85 (sem regressões).
- **Paridade Python ↔ Rust**: **275/275 checagens** (139 da Fase 4 + 22 de
  roteamento/estáticos + 114 da auditoria funcional). Além das seções existentes, três checagens espelham
  `tests/test_api.py`: os mesmos 9 endpoints devolvem 401 sem sessão;
  cabeçalhos de segurança do `/` (CSP/nosniff/DENY/referrer) idênticos; e
  `/api/system` idêntico incluindo `Cache-Control: no-store` e `Content-Type`.
- **Benchmark**: `rust/tests/benchmark.py` (latência mediana/p95, RSS em
  repouso e com 10 WS). Destaques: `/api/processes` **≈175 → ≈9 ms** (≈20×;
  a correção de paridade lê cmdline só das linhas visíveis), `/api/system`
  **2,9 → 1,2 ms**, `/` **5,6 → 1,7 ms**; RSS **53,2 → 14,6 MB**.
  Números e método em `rust/BENCHMARK.md` (indicativos, dependem da VM).
- **Cobertura dos testes pytest**: `rust/tests/COBERTURA-TESTES.md` mapeia
  cada arquivo/caso de `tests/` para testes unitários Rust ou checagens do
  harness, incluindo os casos que no Python usam `monkeypatch`.
- **Deploy**: `deploy/install-rust.sh` + `deploy/painel-rust.service`
  (instalado como `painel.service`) e migração sem conversão com backup
  automático. O instalador agora resolve o Rust sozinho: valida a versão
  (≥ 1.88), instala a stable via rustup em `/opt/rust` quando preciso e grava
  `PANEL_CARGO`/`CARGO_HOME`/`RUSTUP_HOME` no `painel.env`. O script passou por
  `bash -n` e testes isolados das funções de seleção de cargo/versão e de
  persistência do env; a execução real de `apt`/`rustup`/`systemctl` não roda
  neste ambiente de desenvolvimento.
- **Limitação consciente**: o benchmark é de uma VM compartilhada; sirva como
  ordem de grandeza, não como SLA.

### Auditoria funcional Python ↔ Rust (09/12/2026)

Bateria extra de testes comparando os dois backends além do harness da Fase 4
encontrou e corrigiu divergências **funcionais** reais:

- **`/api/processes` listava threads como processos**: o sysinfo trata as
  tasks do Linux como processos próprios; o psutil lista só processos. Além
  disso `cmd` e `user` vinham vazios (refresh sem `with_cmd`/`with_user`) e
  `threads` ficava 1 a menos (`tasks()` não conta a thread principal).
  Corrigido: filtro de TIDs, cmdline lida de `/proc` com as regras do psutil
  (incluindo o fallback `[nome]` e o trailing space de processos com
  setproctitle), nome estendido como o psutil (comm truncado em 15 → basename
  de argv0) e ordenação por (chave, rss) com desempate por PID.
- **`mem_pct` sempre 0.0**: o `System` dos processos não faz refresh de
  memória; agora o total vem de `/proc/meminfo` (MemTotal), como o psutil.
- **`/api/network/processes` quebrava com conexões ativas**: as linhas de
  continuação do `ss` começam com TAB e o parser do Rust só mesclava espaço —
  sobrava lixo tipo `ip: "ato"`. Além disso, taxas eram serializadas como
  float (`877272.0`) em vez de inteiro. E `resolve` vinha da QUERY, quando no
  Python vem de `resolve_dns` (settings); parâmetro extra é ignorado.
- **`/api/files/list` com erro devolvia 400**: no Python o `{"error": …}` do
  `list_dir` sai com **200** (só mkdir/rename/delete viram 400).
- **`mtime` truncado em segundos**: agora float com nanossegundos, como
  `st_mtime` (ex.: `1779145979.081257`).
- **Validação de entrada (422)**: replicada no formato exato do FastAPI/Pydantic
  — `missing`, `string_type`, `float_parsing`/`float_type`, `bool_parsing`/
  `bool_type`, `int_parsing`/`int_from_float`, `list_type`,
  `model_attributes_type` e `json_invalid` com as mensagens e posições do
  decoder do CPython (ex.: `{"a":1,}` → `Illegal trailing comma before end of
  object` na posição da vírgula). `POST /api/login` sem campos agora devolve
  422 (antes 401) e `POST /api/files/mkdir` sem `name` também 422 (antes 400).
  `/api/files/upload` sem `path` e sem `file` devolve os DOIS erros num único
  422, como o FastAPI.
- **Interface web idêntica**: o harness agora compara TODO o `static/` byte a
  byte (status, Content-Type, Content-Length, SHA-256 e HEAD) nos dois
  backends, mais os recursos referenciados pelo `index.html` — prova de que a
  UI servida pelo Rust é idêntica à do Python.

Novas seções no harness: `ui` (estáticos completos), `ui_refs`, `processos`
(invariantes contra `/proc`: sem TIDs, cmd/user preenchidos, threads =
`/proc/<pid>/status`), `files_extra` (copy/move pela ponte HTTP), `config_extra`
(settings + validação de query), `ws_metrics` (hello/sample/403), `corpos`
(71 casos de validação Pydantic) e roteamento (já existente).

### Correção de paridade — erros de roteamento (09/12/2026)

- Auditoria das rotas Python ↔ Rust: todas as rotas do `app/main.py` existem
  no Rust (as `/api/update/*` são extras documentados).
- Divergência encontrada e corrigida: o `StaticFiles` montado em `/` faz o
  FastAPI tratar 404/405 de forma peculiar. O Rust agora replica:
  - arquivo/rota inexistente (GET/HEAD) → **404 JSON** `{"detail":"Not Found"}`
    (antes: corpo vazio);
  - método não permitido → **405 JSON** `{"detail":"Method Not Allowed"}` com
    `Allow: GET, HEAD` (o mount estático sempre oferece GET/HEAD);
  - GET/HEAD em rota que só aceita escrita (ex.: `GET /api/login`) →
    **404 JSON** (cai no estático no Python), não 405;
  - `GET /ws/terminal`/`/ws/metrics` sem upgrade → **404 JSON** (o Starlette
    não casa a rota WebSocket para HTTP);
  - `HEAD /` → **404 JSON** (o `@app.get("/")` só aceita GET e o
    `StaticFiles` sem `html=True` devolve 404 para diretório).
- O `Allow` do axum é injetado pelo `MethodRouter` **depois** do handler; uma
  camada externa de middleware ajusta o cabeçalho final.
- **Paridade Python ↔ Rust**: **275/275 checagens** — as 22 de roteamento
  cobrem a matriz
  de métodos (GET/HEAD/POST/PUT/DELETE/PATCH/OPTIONS) em rota inexistente, em
  rota só de escrita, em estáticos existentes/ausentes e nos WebSockets via
  HTTP, além de content-type/corpo/`Allow`.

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

Testes: `cargo test` da suíte atual e paridade contra o backend Python com
`python3 rust/tests/paridade.py` (exige o venv do Python em `PANEL_PYTHON`,
padrão `/tmp/opencode/cobaltdeck-venv/bin/python`). A contagem de checagens
cresce a cada fase — hoje são 275 (139 da Fase 4 + 136 da auditoria de
roteamento/estáticos/corpos/UI).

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

## Atualização automática (novo recurso — sem contraparte no Python)

`rust/src/update.rs` faz a plataforma se atualizar sozinha a partir do GitHub
(`SavioDesenvolver/CobaltDeck` por padrão). Não participa da paridade: os
endpoints não existem no backend Python, e o frontend os esconde graciosamente
quando respondem 404.

### Configuração pelo painel

Em **Configurações → Atualizações** dá para definir, sem reiniciar:

- **Repositório do GitHub** (`dono/repo`; aceita URL completa e `.git`)
- **Branch**: vazia = automática; preenchida = modo manual
- **Verificar a cada (minutos)**: `0` desliga a verificação automática
  (padrão 360 min = 6 h; mínimo 5 min)
- **Instalar automaticamente**: aplica assim que encontra uma versão nova
  (ligado por padrão; desligue para aprovar manualmente)

A configuração fica em `DATA_DIR/update.json` (chave `config`), separada do
`settings.json` para não afetar a paridade com o Python. Trocar repositório ou
branch invalida a última checagem; valores inválidos são recusados com 400.

### Fluxo

1. `GET /api/update/status` — versão atual (versão/SHA/branch embutidos no
   build), origem, configuração, próxima checagem, resultado da última
   checagem e progresso do job (passos, bytes).
2. `GET/POST /api/update/config` — lê/valida/salva repositório, branch,
   intervalo e instalação automática.
3. `POST /api/update/check` — consulta o GitHub (uma verificação por vez):
   - **Release pronta** (preferido): usa a última release com o asset
     `cobaltdeck-<tag>-linux-<arch>.tar.gz` (contendo o binário `cobaltdeck`
     e, opcionalmente, `static/`). Verifica o sidecar `<asset>.sha256` quando
     existir. Compara a tag com a versão do binário (semver: `2.0.0-rc1` <
     `2.0.0`; prefixo `v` aceito).
   - **Código-fonte** (sem releases): compara o SHA embutido no build
     (`build.rs`) com o último commit da branch; baixa o tarball de
     `codeload.github.com` e compila com `cargo build --release`, embutindo o
     SHA/branch da checagem no binário novo (o tarball não tem `.git`, então
     sem isso o ciclo seguinte não teria como comparar).
   - **Resolução da branch** (modo automático): branch do build → se ela não
     existir no remoto, `default_branch` do GitHub → `main`. A branch usada
     fica em `latest.branch` e o install aplica exatamente essa branch.
4. `POST /api/update/apply` — job em segundo plano (um por vez): baixa,
   verifica, extrai, troca o binário **atomicamente** (backup `cobaltdeck.bak`
   no mesmo diretório), atualiza o `static/` ao lado do executável em layout
   de produção (preservado em desenvolvimento, dentro de `target/`) e reinicia:
   - sob systemd: `systemctl restart painel` (unidade por `PANEL_SYSTEMD_UNIT`
     ou detectada);
   - direto: processo novo em background com `PANEL_BIND_RETRY` e saída
     graceful do antigo (o novo espera a porta liberar).

### Loop automático

`UpdateManager::run_automation` (iniciado no `main.rs`) consulta a config a
cada ciclo e dorme até `last_check + auto_check_secs`; mudanças no painel valem
sem reiniciar. Primeira execução espera 1 min. Com `auto_apply` ligado (padrão)
e havendo versão nova, inicia um único job; um alvo que já falhou não é repetido
até aparecer uma versão diferente (evita loop de instalação quebrada).

### Versão em releases

`build.rs` embute `PANEL_BUILD_VERSION` (a tag, sem `v`) quando definido no
build; sem ele usa a versão do `Cargo.toml`. O workflow
`.github/workflows/release-rust.yml` compila em tags `v*`, empacota
`cobaltdeck` + `static/` + README, gera `cobaltdeck-<tag>-linux-x86_64.tar.gz`
e o `.sha256`, e publica a release. Sem isso, o binário recém-instalado
continuaria se enxergando como desatualizado (loop de update).

### Estado e segurança

- Estado persistido em `DATA_DIR/update.json` (config + última checagem +
  job); job que estava "running" quando o servidor reiniciou é marcado como
  interrompido (o de "done" recarrega concluído).
- O reinício usa o caminho do binário NOVO capturado antes da troca — depois
  do rename, `current_exe()` do processo antigo resolve para o `.bak`.
- Todos os endpoints exigem sessão (`require_user`).

### Variáveis

As variáveis definem os **padrões iniciais**; o que for salvo pelo painel em
`update.json` prevalece.

| Variável | Padrão | Função |
|---|---|---|
| `PANEL_UPDATE_REPO` | `SavioDesenvolver/CobaltDeck` | repositório de origem |
| `PANEL_UPDATE_BRANCH` | automática (build → default → `main`) | branch para o modo fonte |
| `PANEL_UPDATE_INTERVAL` | `21600` (6 h) | intervalo da checagem automática (segundos; 0 desliga) |
| `PANEL_UPDATE_AUTO_APPLY` | ligado | `0`/`false` desliga a instalação automática |
| `PANEL_BUILD_VERSION` | versão do `Cargo.toml` | versão embutida no binário (workflow usa a tag) |
| `PANEL_GITHUB_TOKEN` | — | token Bearer (limites da API) |
| `PANEL_UPDATE_API_BASE` | `https://api.github.com` | base da API (GitHub Enterprise/testes) |
| `PANEL_UPDATE_CODELOAD_BASE` | `https://codeload.github.com` | base dos tarballs |
| `PANEL_CARGO` | — | caminho do cargo para o modo fonte (o instalador grava) |
| `PANEL_SYSTEMD_UNIT` | detectado | unidade a reiniciar |
| `PANEL_NO_RESTART` | — | definido: troca o binário mas não reinicia |
| `PANEL_BIND_RETRY` | 1 | tentativas de bind (o filho usa 30) |

### Validação (10/12/2026)

- **cargo test**: 89/89 (inclui normalização de repositório/branch/intervalo,
  persistência da config e status do modo automático).
- **Paridade Python ↔ Rust**: 275/275 — o `static/` novo é servido byte a byte
  igual pelos dois backends, e as rotas `/api/update/*` continuam extras do
  Rust (o Python responde 404 e a seção fica oculta).
- **E2E do auto update** (API do GitHub simulada localmente): login → status →
  config inválida recusada (400) → config salva e normalizada → check com
  fallback de branch (`rust` 422 → `default_branch` `main`) → atualização
  disponível → loop automático registrando a checagem → branch configurada
  inexistente devolvendo 502 com mensagem acionável.
- **E2E real contra o GitHub** (modo fonte): check com o commit real de
  `main` (`ee2ec6a`), download do tarball (355 KB) e erro correto — a branch
  sem `rust/Cargo.toml` recusa com a mensagem de orientação.
- **E2E do ciclo completo de release** (API do GitHub simulada localmente):
  check (v9.9.9 > 2.0.0-migration.1) → apply → download de 33 MB → sha256
  conferido → extração → troca do binário (backup `.bak`) → `static/`
  atualizado → shutdown graceful (flush de energia) → reinício automático →
  o processo novo executa EXATAMENTE o binário da release e `status` recarrega
  o job como `done` com os passos em ordem.
- Bugs pegos no caminho e corrigidos: (1) let-else invertido no `start_apply`
  (409 errado com atualização disponível); (2) `copy_dir_recursive` deixava
  arquivos antigos no `static/` — substituído por troca limpa com rename;
  (3) reinício executava o `.bak` (current_exe pós-rename) — caminho novo
  capturado antes da troca; (4) job "done" recarregava como "failed" e os
  passos saíam fora de ordem.

---

## Data Center Mode — Fase 1 (10/12/2026)

Fundação opcional multi-Node, implementada sem alterar os contratos do modo
single-server. Decisões e roadmap completos em `docs/DATA-CENTER.md`.

- `src/infra/model.rs`: schema versionado, validações, status derivado e Node
  local sintético.
- `src/infra/store.rs`: `infrastructure.json` atômico, recuperação de arquivo
  corrompido com cópia de segurança, CRUD e auditoria JSONL.
- `src/infra/routes.rs`: `/api/v1/infrastructure/*`, autenticação e limite de
  corpo de 256 KiB, isolados das rotas de paridade.
- `static/js/infrastructure.js` e `static/css/infrastructure.css`: toggle em
  Configurações, navegação condicional, overview, lista/detalhe e CRUD de Nodes.
- Data Center OFF por padrão. Desligar ou reiniciar preserva Nodes e configuração.
- Agent, workloads, console e power management continuam explicitamente fora
  desta fase; nenhuma operação é simulada.

### Validação da Fase 1

- `cargo test`: **99/99** (90 anteriores + 9 testes de infraestrutura).
- Paridade Python ↔ Rust: **275/275**, incluindo os novos estáticos servidos
  byte a byte pelos dois backends.
- `cargo build --release`: concluído.
- E2E HTTP em instalação isolada: 401 sem sessão, default OFF, Node local
  online, ativação, cadastro 201, validações 400, edição/desabilitação,
  overview, preservação ao desativar, proteção do Node local, remoção 200/404
  e endpoints antigos 200.
- Reinício real do processo com `infrastructure.json` contendo Node remoto:
  configuração OFF e cadastro preservados.

---

## Data Center Mode — Fase 2: Agent push HTTPS (11/12/2026)

Segundo binário do mesmo crate, sem porta de entrada nos Nodes e sem alterar o
modo single-server.

- `src/infra/protocol.rs`: contrato tipado Master ↔ Agent, validação de
  snapshots (versão, finitos, limites de arrays/discos) e enrollment.
- `src/infra/store.rs`: enrollments de uso único com TTL de 15 min e apenas
  `token_hash`; token permanente vinculado ao Node e também só como hash;
  ingest com intervalo mínimo por Node, rate limit por origem, ring de 360
  métricas, status derivado, `test-connection`, capacidades e overview.
- `src/infra/routes.rs`: `/agent/master` (fingerprint TLS), `/agent/enroll`,
  `/agent/ingest`, `/{id}/enrollment`, `/{id}/test-connection`,
  `/{id}/capabilities` e `/{id}/metrics`.
- `src/lib.rs` + `src/agent/*` + `src/bin/cobaltdeck-agent.rs`: coleta real com
  `sysinfo`, cliente HTTPS, enrollment, push, backoff e `--once`.
- Segredos no Node: token cifrado com ChaCha20-Poly1305 em `agent.json` (0600)
  e chave de 32 bytes separada em `agent.key` (0600). No Master, só hashes.
- TLS: validação de hostname/certificado/fingerprint SHA-256; o Agent usa TLS
  nativo (OpenSSL) para aceitar o autoassinado `CA:TRUE` do instalador, enquanto
  o backend e o updater permanecem em `rustls`. Não há
  `danger_accept_invalid_certs`.
- `deploy/install-agent.sh` e `deploy/cobaltdeck-agent.service`: usuário de
  serviço sem privilégios, `NoNewPrivileges`, `ProtectSystem=strict`,
  `PrivateTmp`, `RestrictAddressFamilies`; token só por ambiente/`read -s`.
- Release passa a publicar `cobaltdeck` + `cobaltdeck-agent` + `static/`.

### Validação da Fase 2

- `cargo test`: **115/115** (107 do servidor + 8 da biblioteca do Agent).
- Paridade Python ↔ Rust: **277/277** (os novos estáticos também são
  comparados byte a byte).
- `cargo build --release --locked`: concluído com os dois binários.
- E2E real em HTTPS autoassinado: enrollment aceito, primeiro push 200,
  segundo push usando o token cifrado, replay do enrollment recusado (401),
  token em Node errado recusado (403), fingerprint incorreto recusado antes de
  qualquer requisição e segredos ausentes de `infrastructure.json`/`agent.json`.
- Verificado que `agent.key` e `agent.json` ficam com modo `0600`.

---

## Data Center Mode — Fases 3–8: conectores, energia, exportação e papéis (12/12/2026)

Conclui o recurso multi-Node sem alterar o modo single-server. Arquitetura e
limitações completas em `docs/DATA-CENTER.md`.

- `src/infra/model.rs`: schema de conexões (Docker, Proxmox, libvirt, IPMI,
  Redfish, WoL), validação de socket absoluto/URL HTTPS/URI allowlist/MAC,
  `public_json()` sem segredos, papéis no `StoreFile` e campos de exportação.
- `src/infra/secrets.rs`: ChaCha20-Poly1305 com chave de 32 bytes em
  `DATA_DIR/infrastructure.key` (0600), fora do JSON.
- `src/infra/docker.rs`: cliente HTTP próprio sobre socket Unix, inventário,
  logs limitados, ações tipadas e proteção contra path injection.
- `src/infra/proxmox.rs`: API HTTPS oficial, CA opcional, inventário de VMs/
  LXC/storage/tarefas e ciclo de vida.
- `src/infra/libvirt.rs`: `virsh` com argumentos fixos, URI allowlist, listagem,
  storage e ciclo de vida local.
- `src/infra/power.rs`: IPMI (`ipmitool` com senha por ambiente), Redfish e
  Wake-on-LAN com magic packet/SecureOn.
- `src/infra/export.rs`: bundle JSON, CSV e Prometheus.
- `src/infra/store.rs`: conexões cifradas, inventário/workloads, fila de
  operações, resultados do Agent, eventos persistentes, export jobs,
  agendamento, papéis e autorização auxiliar.
- `src/infra/routes.rs`: autorização `viewer`/`operator`/`admin` no backend,
  rotas de conexões, workloads, operações, logs, console, energia, eventos,
  auditoria, exportação e papéis.
- `src/agent/exec.rs` + `src/agent/client.rs`: coleta Docker e execução de
  operações tipadas no Agent, com resultados no snapshot.
- `src/main.rs`: tarefa que executa exportações agendadas a cada 30 s.
- Frontend: abas Nodes/Eventos/Exportação/Acesso, detalhe com Resumo/Workloads/
  Armazenamento/Energia/Conexões, formulários completos e gating por papel.
- `static/css/infrastructure.css`: componentes das novas telas.

### Decisões

- Operações Docker em Nodes remotos são enfileiradas e entregues no próximo
  push do Agent; o Master não abre socket Docker remoto.
- Proxmox é chamado diretamente pelo Master via HTTPS. libvirt local usa
  `virsh`; **libvirt remoto é recusado explicitamente** (sem SSH/socket remoto).
- Consoles VNC/SPICE não são proxiados: a rota responde `available:false` com
  motivo e registra auditoria. Nenhuma porta é exposta.
- Energia sempre separada de OS/conectividade; ações destrutivas exigem
  `confirm:true`.
- Exportações podem ser baixadas ou enviadas por POST HTTPS; token Bearer
  cifrado, nunca devolvido pela API.
- Papéis: mapa vazio = todos admin (compatibilidade); mapa explícito exige ao
  menos um admin e usuários não listados viram viewer.

### Validação das Fases 3–8

- `cargo test --lib`: **15/15**; `cargo test --bin cobaltdeck`: **139/139** —
  **154 testes** no total.
- Novos testes cobrem papéis, cifra de credenciais, validação de conexões,
  export jobs, eventos/retenção, operações/confirmação, energia/estado separado
  e recusa explícita de libvirt remoto.
- Paridade Python ↔ Rust: **277/277** (rotas v1 seguem extras Rust-only e o
  `static/` é comparado byte a byte).
- `cargo build --release --locked`: concluído com `cobaltdeck` e
  `cobaltdeck-agent`.
- E2E em loopback: **43 verificações** passaram, incluindo config OFF/ON,
  segredos ausentes da API/arquivo, Docker indisponível explícito, WOL/power,
  Node remoto, enrollment, operação remota enfileirada, confirmação
  obrigatória, logs/console indisponíveis, eventos/auditoria, exportação
  JSON/CSV/Prometheus, jobs, token cifrado, frontend novo e bloqueio de viewer.
- `node --check static/js/infrastructure.js`: sem erros.

### Limitações

- Consoles VNC/SPICE indisponíveis; libvirt remoto e logs de containers remotos
  indisponíveis; métricas em ring de memória (360 pontos/Node).
- IPMI/Redfish/WoL, Docker, Proxmox e libvirt reais não estavam disponíveis no
  ambiente; a validação usou testes unitários, mocks e indisponibilidade
  explícita, sem simular sucesso operacional.
