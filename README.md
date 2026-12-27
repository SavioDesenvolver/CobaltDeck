<div align="center">

# 🖥️ CobaltDeck

**Painel de controle web para servidores Linux — estilo Cockpit, do seu jeito.**

[![Rust](https://img.shields.io/badge/Rust-1.88%2B-000000?style=flat-square&logo=rust&logoColor=white)](https://www.rust-lang.org)
[![Python](https://img.shields.io/badge/Python-3.11%2B-3776AB?style=flat-square&logo=python&logoColor=white)](https://python.org)
[![Debian](https://img.shields.io/badge/Debian-13%20(Trixie)-A81D33?style=flat-square&logo=debian&logoColor=white)](https://www.debian.org)
[![License](https://img.shields.io/badge/License-MIT-blue?style=flat-square)](LICENSE)

</div>

---

## 📸 Screenshots

| Visão Geral | Discos & RAID | Terminal |
|:-----------:|:-------------:|:--------:|
| ![Visão Geral](docs/screenshots/visao-geral.png) | ![Discos](docs/screenshots/discos.png) | ![Terminal](docs/screenshots/terminal.png) |

---

## ✨ O que é o CobaltDeck?

CobaltDeck é um **painel de administração de servidor** que roda no navegador, desenvolvido do zero com tema azul escuro (Cobalt), inspirado no estilo do Cockpit do Ubuntu — mas construído do zero para ser mais leve, bonito e personalizável.

Backend em **Rust (axum + tokio)**, frontend em **HTML/CSS/JS puro** (sem frameworks externos), responsivo para desktop e celular. O backend Python (FastAPI) permanece no repositório como **referência de paridade**: o harness compara os dois e qualquer divergência de contrato é tratada como bug.

> **Migração concluída (backend principal)**: as fases 1–4 replicaram todo o backend em Rust com paridade validada de ponta a ponta — **277 checagens** Python ↔ Rust e **164 testes unitários** Rust (15 da biblioteca + 149 do binário). Ganhos medidos: `/api/processes` **≈175 → ≈8,6 ms** (≈20×) e RSS em repouso **53,2 → 14,6 MB** (benchmark em `rust/BENCHMARK.md`). Estado, decisões e validação em `rust/MIGRACAO.md`.

---

## 🚀 Funcionalidades

### 📊 Visão Geral — em tempo real

- **CPU**: uso de 0 a 100%, por núcleo, temperatura, gráfico histórico ao vivo
- **Consumo em watts**: usa o melhor sensor disponível — IPMI (máquina inteira), RAPL (Intel/AMD), hwmon ou bateria; indica se é medido ou estimado
- **RAM**: uso em % e quantidade total/usada + swap
- **Rede**: upload e download em tempo real (gráfico ao vivo, interface detectada)
- **Sistema operacional**: versão exata do Debian, kernel, uptime, carga média, modelo do processador

Clique em qualquer gráfico para ver os **processos** que mais consomem aquele recurso (CPU, memória ou rede com destino das conexões).

---

### 💽 Discos

- Detecta todos os discos automaticamente — **HDD SATA**, **SSD SATA**, **SSD NVMe**, **USB**, disco virtual
- Ícones diferentes para cada tipo de disco
- Mostra temperatura, leitura/escrita em tempo real e status SMART
- **RAID (mdadm)**: mostra as linhas de conexão entre os discos que formam o array
- **ZFS, Btrfs multidisco, LVM**: exibe as pools com seus membros
- Botão para abrir direto o gerenciador de arquivos da pool montada
- Lista se atualiza sozinha quando você adiciona ou remove discos

---

### 📁 Arquivos

Gerenciador de arquivos completo, dentro do navegador:

- Navega por qualquer caminho do sistema e pelas pools de discos
- **Visualização inline**: imagens, vídeos, áudio, PDF, texto e código (com syntax highlight)
- Upload, download, criação de pastas, renomear, excluir
- **Montagem de compartilhamentos de rede**:
  - **SMB** (Windows/Samba)
  - **FTP / FTPS**
- **Transferências em segundo plano no servidor**: a transferência roda no servidor, você pode fechar o navegador e desligar o computador — ela continua até terminar
- Mover arquivos entre o servidor e outro servidor via rede, direto pelo painel

---

### 🔌 IPMI (Energia, Tensões e Ventoinhas)

Telemetria da controladora BMC direto no painel (`ipmitool`):

- **Consumo de energia** em watts em tempo real (gráfico ao vivo + DCMI Mín/Médio/Máx)
- **Ventoinhas (RPM)** em gráfico ao vivo + **controle manual de velocidade** (`-` / `+`, slider, % objetivo) e retorno ao modo **Automático (BMC)**, com suporte a perfis Dell iDRAC, Supermicro, Intel BMC, ASRock Rack e PWM hwmon
- **Temperaturas** (pico e média em tempo real) e **Tensões (V)** com limites LCR/UCR
- Tabela completa de sensores com filtros por categoria e busca

> **Atenção:** comandos raw de ventoinha variam por placa. O modo automático de detecção não envia comandos quando o fabricante é desconhecido; nesse caso, selecione explicitamente o perfil correto. Teste primeiro em um ambiente seguro e mantenha a opção de retorno à BMC disponível.

---

### ⚡ Energia (consumo, custos e fontes)

Contador de energia elétrica que transforma o consumo em dinheiro:

- **Consumo em watts ao vivo** com a melhor fonte disponível — **IPMI primeiro**, depois RAPL, hwmon, bateria e estimativa pela CPU
- **Tensões (V) e correntes (A) das fontes** reportadas pela BMC (sensores PS1/PS2/PSU), quando existirem
- **Tarifa configurável**: preço do kWh e símbolo da moeda (R$, $, €, etc.), guardado no servidor
- **Custos calculados em tempo real**: custo por hora, projeção de 24 h, hoje, mês e total desde o início
- **Gráficos por período**: dia a dia (30 dias), por semana, por mês e por ano — alternando entre custo e kWh
- **Horário de maior gasto**: perfil das 24 horas do dia com a média por dia e o pico destacado (quantidade e preço)
- **Histórico persistente**: o consumo é integrado por hora em `/var/lib/painel/` e sobrevive a reinicializações — cada balde guarda a tarifa vigente, então mudar o preço não reescreve o passado
- Retenção de ~2 anos de dados horários, coleta a cada 5 s, lacunas longas (servidor desligado) não são contabilizadas

> Os custos dependem da tarifa que você informar. Sem IPMI/RAPL, o consumo é estimado pela carga da CPU e os valores são aproximados.

---

### 📼 Mídias: Fita LTO e CD/DVD *(Beta)*

Ativável em **Configurações → Leitor de fita LTO e CD/DVD (Beta)**:

- **Fitas LTO (`/dev/nst*`)**: status `mt`, rebobinar/EOD/ejetar/apagar, ler índice (`tar -tvf`), extrair e gravar em segundo plano
- **CD / DVD (`/dev/sr*`)**: montar somente leitura para abrir em **Arquivos**, extrair `.iso`, gravar arquivos/pastas ou gravar `.iso` via `xorriso` / `growisofs` / `wodim`

O instalador inclui `ipmitool`, `mt-st`, `xorriso` e `eject`. Para atualizar uma instalação existente sem executar o instalador completo, use `sudo apt install ipmitool mt-st xorriso eject`. Fitas e discos ópticos são mídias físicas: confira dispositivo, posição da fita e conteúdo antes de qualquer gravação ou exclusão.

---

### 🏢 Servidores — Data Center Mode *(Fases 1–8)*

Recurso **opcional e desligado por padrão**, ativável em **Configurações → Gerenciamento de servidores**. Com o modo desligado, a experiência single-server permanece inalterada e nenhum Agent é necessário.

- Item **Servidores** na navegação somente quando o modo está ativo e o backend oferece a API v1
- O Master monitora a si mesmo como Node `local`, reutilizando a coleta já existente
- **Adicionar servidor informando só o acesso SSH**: o painel usa OpenSSH para testar o servidor, instalar o `cobaltdeck-agent`, configurar o systemd e conectar o Agent ao Master automaticamente. Senha/chave e senha sudo são usadas somente nessa requisição, ficam em arquivos temporários `0600` e nunca são salvas nem aparecem em argumentos de processo
- Se o servidor já tiver um CobaltDeck instalado (`/opt/painel`, `/var/lib/painel` ou `painel.service`), o painel detecta o serviço, lê configurações não secretas e **importa os servidores cadastrados** naquele painel (sem sobrescrever dados, credenciais ou conexões existentes)
- O provisionamento exige HTTPS no Master (ou `PANEL_PUBLIC_URL=https://...`) e usa o fingerprint SHA-256 do certificado para validar o Agent; a edição de cadastro e os endpoints de enrollment permanecem disponíveis para casos avançados
- Cadastro, edição, habilitação/desabilitação e remoção de servidores remotos, com validação e confirmação
- Overview com estados `online`, `offline`, `degraded`, `unknown` e `disabled`; dados ausentes nunca são inventados
- Configuração em `infrastructure.json`, eventos em `infrastructure_events.jsonl` e auditoria em `infrastructure_audit.jsonl`, separados de `settings.json`
- Desativar o modo ou reiniciar o Master **preserva servidores, configurações, credenciais, eventos e histórico**
- Rotas novas sob `/api/v1/infrastructure/*`; no backend Python elas não existem e a seção fica oculta
- **Agent Rust opcional por push HTTPS**, sem porta de entrada no Node, com coleta real de CPU, RAM, rede, filesystems e hardware
- Enrollment de uso único com validade de 15 minutos; token permanente vinculado ao servidor, apenas como hash no Master e cifrado em repouso no Agent
- Certificado autoassinado validado por fingerprint SHA-256; com o pin ativo o IP/hostname de acesso pode variar, sem opção para desabilitar TLS por padrão
- Ring limitado de métricas por servidor, detecção de dados antigos/offline, reconexão com backoff, limites de payload e taxa
- **Docker** local e remoto: inventário, logs limitados e ciclo de vida (`start`/`stop`/`restart`/`pause`/`unpause`) auditado; operações em servidores remotos vão na fila tipada do Agent
- **Proxmox VE** por API HTTPS (VMs/LXC, storage e ciclo de vida) e **libvirt local** via `virsh` com URI allowlist; libvirt remoto é explicitamente indisponível
- **Energia** por IPMI, Redfish e Wake-on-LAN, com estado de energia separado de conectividade e confirmação obrigatória para ações destrutivas
- **Exportação** JSON/CSV/Prometheus por download ou destino HTTPS, com regras persistentes, token cifrado e agendador de 30 s
- **Papéis viewer/operator/admin** aplicados no backend; mapa vazio mantém o comportamento anterior (todos admin)
- **Consoles VNC/SPICE** retornam indisponível com motivo explícito; nenhuma porta é aberta e nenhuma operação é simulada

Limitações reais desta versão: consoles não implementados, libvirt remoto/logs de containers remotos indisponíveis, histórico de métricas em memória (360 pontos/servidor) e validação de IPMI/Redfish/WoL/Docker/Proxmox/provisionamento SSH feita com testes, mocks e um `ssh` simulado, não com hardware/hosts remotos reais. Arquitetura, API, papéis, testes e limitações em [`docs/DATA-CENTER.md`](docs/DATA-CENTER.md).

#### Adicionar um servidor

1. Ative o gerenciamento de servidores em **Configurações → Gerenciamento de servidores**.
2. Em **Servidores**, clique em **Adicionar servidor** e informe o IP/hostname, o usuário com sudo e a senha. Em **Opções avançadas** ficam porta SSH, nome amigável, chave privada e uma senha sudo diferente (quando não for a mesma do SSH).
3. O CobaltDeck conecta por SSH, instala o Agent, configura o serviço e, se encontrar outro painel CobaltDeck no servidor, importa os dados dele. O resultado mostra o que foi encontrado e importado. Servidores remotos sem Agent também mostram o botão **Configurar** na lista.

O Agent roda com usuário sem privilégios e envia snapshots por HTTPS. Com fingerprint SHA-256 configurado, exige o certificado exato no handshake e verifica sua validade. O IP ou hostname de acesso pode variar. O token permanente é cifrado em `agent.json` (0600) e a chave fica separada em `/etc/cobaltdeck-agent/agent.key` (0600). O Master guarda somente o hash do token. A instalação por SSH requer Linux com `/dev/shm` em tmpfs nos dois lados e usa a senha SSH também no `sudo` quando nenhuma senha sudo separada é informada. A instalação manual usa `deploy/install-agent.sh`.

---

### 🔄 Atualizações (automáticas, pelo GitHub)

Em **Configurações → Atualizações** o painel se atualiza sozinho a partir deste repositório:

- **Repositório, branch, intervalo e instalação automática** configuráveis na própria tela (salvos no servidor, sem reiniciar). Branch vazia = automática (branch do build → `default_branch` do GitHub → `main`)
- **Verificar atualizações**: consulta o GitHub e compara com a versão instalada; por padrão verifica a cada **6 horas**
- **Atualizar agora**: baixa, confere o sha256, troca o binário (com backup) e **reinicia sozinha** — sob systemd via `systemctl restart painel`, ou relançando o processo com espera de porta
- **Instalar automaticamente** (ligado por padrão): aplica assim que encontra uma versão nova — dá para desligar na mesma tela se preferir aprovar manualmente
- Duas fontes, na ordem: **release publicada** com os binários prontos (`cobaltdeck-*-linux-<arch>.tar.gz`) ou, na falta dela, o **commit verificado da branch**, compilado no servidor com `cargo build --release --locked`
- O progresso aparece ao vivo (download, verificação, extração, troca) e o `static/` do frontend e o `cobaltdeck-agent` são atualizados junto em layout de produção

Para publicar uma versão, empurre uma tag `v*` em um commit que contenha `rust/`: o workflow `.github/workflows/release-rust.yml` compila o backend Rust, empacota `cobaltdeck` + `cobaltdeck-agent` + `static/` e cria a release com o `.sha256` que o painel consome. Enquanto a branch publicada (ou `main`) não tiver `rust/` e não houver release, a checagem funciona mas a instalação pelo modo fonte recusa com uma mensagem explicativa.

Variáveis (padrões iniciais; o painel prevalece): `PANEL_UPDATE_REPO` (padrão `SavioDesenvolver/CobaltDeck`), `PANEL_UPDATE_BRANCH`, `PANEL_UPDATE_INTERVAL`, `PANEL_UPDATE_AUTO_APPLY`, `PANEL_GITHUB_TOKEN` (limites da API), `PANEL_SYSTEMD_UNIT` e `PANEL_NO_RESTART`. Detalhes em `rust/MIGRACAO.md`.

---

### 🖥️ Terminal

Shell completo no navegador:

- Sessão real via WebSocket PTY — suporte a cores ANSI, `clear`, `nano`, `htop`, `vim`
- Várias **abas** de terminal ao mesmo tempo
- Executa como o usuário que fez login (não como root genérico)
- Barra de teclas rápidas no celular (Ctrl, Tab, setas, Esc)

---

### 🎨 Temas e personalização

- **Tema azul escuro** (padrão — Cobalt)
- **Tema claro**
- **Tema preto**
- **Cor principal personalizável** — salva por usuário no servidor
- Toggle rápido claro/escuro no topo

---

### 🔐 Segurança

- Login com os **usuários reais do sistema** (Debian PAM)
- Somente usuários dos grupos configurados em `PANEL_ALLOWED_GROUPS` (padrão: `sudo`, `root`)
- 5 senhas erradas → IP bloqueado por 60 segundos
- Cookie de sessão `HttpOnly` + `SameSite=Strict` (+ `Secure` quando servido por HTTPS)
- HTTPS com certificado autoassinado (gerado automaticamente na instalação)
- Headers de segurança HTTP: `X-Frame-Options`, `CSP`, `X-Content-Type-Options`

---

## ⚡ Instalação rápida

### Requisitos

- Debian 13 (Trixie) — ou derivado
- `sudo` / acesso root
- Internet no servidor para baixar dependências e, se necessário, o Rust
- **Rust não precisa ser instalado à mão**: o instalador baixa a toolchain
  stable via rustup em `/opt/rust` quando não houver uma compatível (≥ 1.88).
  Use `--no-rust` para proibir esse download ou `--no-build` com um binário pronto.

### Instalar (ou atualizar) em 1 comando

A branch `main` já vem com o backend Rust. Clonando direto do GitHub (recomendado):

```bash
git clone https://github.com/SavioDesenvolver/CobaltDeck.git painel
cd painel && sudo bash deploy/install-rust.sh
```

Recebeu um `.zip`? Extraia e rode o mesmo instalador:

```bash
unzip painel.zip -d painel && cd painel && sudo bash deploy/install-rust.sh
```

> O instalador é **idempotente**: funciona tanto para instalação do zero quanto para atualizar uma versão antiga.  
> Suas configurações, certificados, montagens e cores de usuário são preservados (backup automático em `/var/backups/painel-pre-rust-*.tar.gz`).
>
> Na primeira vez ele instala o Rust sozinho (toolchain stable em `/opt/rust`),
> grava `PANEL_CARGO`/`CARGO_HOME`/`RUSTUP_HOME` em `/etc/painel/painel.env` e
> compila o backend. Nas próximas execuções reaproveita a mesma toolchain.

Se já houver um binário em `rust/target/release/cobaltdeck`, use `--no-build`. Os pacotes de release que incluem o instalador também aceitam a instalação direta:

```bash
# No diretório extraído do pacote de release
sudo bash deploy/install-rust.sh --no-build
```

> Sem `--no-build`, usar `--no-rust` evita qualquer download de Rust; nesse caso
> é preciso já ter uma toolchain ≥ 1.88 instalada.

> A instalação em Python continua disponível via `deploy/install.sh` (mantida como referência de paridade). Os dois compartilham o mesmo `/var/lib/painel`.

Depois acesse:

```
https://IP-DO-SERVIDOR:9443
```

> O navegador vai avisar sobre o certificado autoassinado na primeira vez — é esperado. Clique em "Avançado → Prosseguir".

### O que o instalador faz

1. Instala dependências de runtime (`libpam0g`, `smartmontools`, `mdadm`, `cifs-utils`, `openssl`, `ipmitool`, `mt-st`, `xorriso`, `eject`, etc.) — **sem Python**
2. Garante o Rust ≥ 1.88: usa uma toolchain existente ou instala a stable via rustup em `/opt/rust` (`--no-rust` desativa o download)
3. Compila o backend Rust com `cargo build --release --locked` ou usa o binário pronto com `--no-build`
4. Copia o binário e o `static/` (frontend intacto) para `/opt/painel`
5. Para o serviço antigo e faz backup de `/var/lib/painel` antes da troca
6. Gera certificado TLS autoassinado em `/etc/painel/tls/` (apenas se não existir)
7. Cria/atualiza `/etc/painel/painel.env` e grava `PANEL_CARGO`, `CARGO_HOME` e `RUSTUP_HOME` para o auto update compilar em segundo plano
8. Instala e inicia o serviço `painel.service` via systemd (agora apontando para o binário Rust)

---

## 🔄 Atualizar ou reiniciar

```bash
# Apenas reiniciar o serviço
sudo systemctl restart painel

# Atualizar a partir do clone do GitHub (no diretório do clone)
cd /caminho/do/clone && git pull && sudo bash deploy/install-rust.sh

# Ou atualizar com novo zip
unzip painel.zip -d painel && cd painel && sudo bash deploy/install-rust.sh
```

---

## ⚙️ Configuração

Edite `/etc/painel/painel.env` no servidor:

```env
PANEL_HOST=0.0.0.0
PANEL_PORT=9443

# Grupos que podem entrar (separados por vírgula). Root sempre pode.
PANEL_ALLOWED_GROUPS=sudo,root
```

Depois de editar:

```bash
sudo systemctl restart painel
```

---

## 🔋 Consumo em watts

O painel usa o melhor sensor disponível, nesta ordem:

| Prioridade | Fonte | Cobertura |
|:----------:|-------|-----------|
| 1 | **IPMI** (`ipmitool`) | Consumo real da máquina inteira |
| 2 | **RAPL** (`/sys/class/powercap`) | CPU + RAM (Intel e AMD) |
| 3 | **hwmon** | Sensores do kernel |
| 4 | **Bateria** (`/sys/class/power_supply`) | Notebooks |
| 5 | **Estimativa** | Baseada na carga da CPU × TDP configurado (somente sem sensor real) |

A tela sempre indica se o valor é **medido** ou **estimado**. Falhas
transitórias de IPMI/RAPL reaproveitam a última medida válida; a estimativa só
aparece quando **nenhum** sensor real está disponível, para o consumo não ficar
alternando entre uma leitura real e "estimado pela carga da CPU".

Para IPMI real (consumo da tomada):
```bash
sudo apt install ipmitool
```

---

## 🛠️ Desenvolvimento local

### Backend Rust (principal)

```bash
cd rust

# Rode em modo dev (sem PAM — login fixo para testes)
PANEL_DEV_AUTH=usuario:senha PANEL_PORT=9443 PANEL_HOST=127.0.0.1 \
  PANEL_STATIC_DIR=../static cargo run --release

# Testes unitários
cargo test

# Paridade contra o backend Python (precisa do venv)
cargo build --release --locked
PANEL_PYTHON=/caminho/do/venv/bin/python python3 tests/paridade.py

# Benchmark comparativo
PANEL_PYTHON=/tmp/opencode/cobaltdeck-venv/bin/python \
  python3 tests/benchmark.py
```

### Backend Python (referência de paridade)

```bash
# Instale as dependências
pip install -r requirements.txt pytest httpx

# Rode em modo dev (sem PAM — login fixo para testes)
PANEL_DEV_AUTH=usuario:senha PANEL_PORT=9443 PANEL_HOST=127.0.0.1 python run.py

# Rode os testes
python -m pytest -v
```

> `PANEL_DEV_AUTH` substitui o PAM por um login fixo. **Nunca use em produção.**  
> `PANEL_MOCK_DISKS=arquivo.json` carrega discos de exemplo para testar a tela de RAID.

---

## 🏗️ Arquitetura

```
painel/
├── rust/                  # BACKEND PRINCIPAL (Rust)
│   ├── src/
│   │   ├── main.rs        # axum/tokio: HTTP/HTTPS, TLS e middlewares
│   │   ├── routes.rs      # Rotas HTTP + WebSocket
│   │   ├── auth.rs        # PAM, sessões e rate-limit
│   │   ├── settings.rs    # Settings e preferências de usuário
│   │   ├── files.rs       # Gerenciador de arquivos
│   │   ├── mounts.rs      # Montagem SMB/FTP e caminhos ftp://
│   │   ├── media.rs       # Fitas LTO e CD/DVD (beta)
│   │   ├── transfers.rs   # Transferências em segundo plano
│   │   ├── energy.rs      # Contador de energia/custos
│   │   ├── terminal.rs    # PTY por WebSocket
│   │   ├── disks.rs ipmi.rs netproc.rs procs.rs metrics.rs ws.rs
│   │   ├── infra/         # Data Center Mode: modelo, conectores, energia, export e API v1
│   │   ├── agent/         # Coleta, cliente HTTPS e segredos do Agent
│   │   ├── bin/cobaltdeck-agent.rs # Binário opcional do Agent
│   │   ├── lib.rs         # Compartilhamento do protocolo com o Agent
│   │   └── update.rs      # Atualização automática pelo GitHub
│   ├── tests/
│   │   ├── paridade.py    # Harness Python ↔ Rust (277 checagens)
│   │   ├── benchmark.py   # Latência/RSS comparativos
│   │   └── COBERTURA-TESTES.md
│   ├── BENCHMARK.md
│   └── MIGRACAO.md        # Documento-mestre da migração
├── app/                   # Backend Python (REFERÊNCIA de paridade)
│   ├── main.py            # FastAPI: rotas HTTP e WebSocket
│   ├── auth.py            # Autenticação PAM + sessões + rate-limit
│   ├── config.py          # Settings e preferências de usuário
│   ├── files.py           # Gerenciador de arquivos (browse, upload, download, delete)
│   ├── mounts.py          # Montagem SMB e FTP/FTPS
│   ├── media.py           # Suporte beta a fitas LTO e CD/DVD em background
│   ├── transfers.py       # Transferências em background no servidor
│   ├── energy.py          # Contador de energia: integração horária, custos e agregações
│   ├── terminal.py        # WebSocket PTY (shell no navegador)
│   └── collectors/
│       ├── system.py      # CPU, RAM, rede, watts, info do SO
│       ├── disks.py       # Inventário de discos, RAID, ZFS, Btrfs, LVM
│       ├── ipmi.py        # Sensores IPMI (energia, tensões, RPM) e controle PWM
│       ├── procs.py       # Tabela de processos por CPU/RAM
│       └── netproc.py     # Processos por rede com destinos
├── static/
│   ├── index.html         # SPA (Single Page App)
│   ├── css/style.css      # Temas: dark cobalt, light, black + cor customizável
│   ├── css/infrastructure.css # Componentes do Data Center Mode
│   └── js/
│       ├── app.js         # Lógica principal do frontend (gráficos, WS, etc.)
│       ├── infrastructure.js # UI opcional de Nodes e infraestrutura
│       └── theme.js       # Troca de temas e cor do usuário
├── deploy/
│   ├── install-rust.sh    # Instalador principal (backend Rust)
│   ├── install-agent.sh   # Instalador opcional do Agent em Nodes
│   ├── cobaltdeck-agent.service # Unit systemd sem privilégios do Agent
│   ├── painel-rust.service # Unit systemd do binário Rust
│   ├── install.sh         # Instalador Python (referência)
│   └── painel.service     # Unit systemd do Python
├── tests/                 # Suíte pytest de referência (Python)
│   ├── test_api.py
│   ├── test_disks.py
│   ├── test_energy.py
│   ├── test_files_transfers.py
│   ├── test_ipmi.py
│   └── test_media.py
└── requirements.txt
```

---

## 📦 Stack

| Camada | Tecnologia |
|--------|-----------|
| Backend | Rust 1.88+, axum, tokio, rustls, sysinfo |
| Frontend | HTML5, CSS3, JavaScript (sem frameworks) |
| Terminal | WebSocket + PTY (`posix_openpt`/`fork`/`execve`) |
| Autenticação | PAM (usuários reais do sistema) |
| HTTPS | rustls (certificado autoassinado) |
| Serviço | systemd |
| Discos | mdadm, ZFS, Btrfs, LVM, smartmontools |
| Rede SMB | cifs-utils |
| Referência de paridade | Python 3.11+ (FastAPI/uvicorn) + harness `rust/tests/paridade.py` |

---

## 📄 Licença

MIT © [SavioDesenvolver](https://github.com/SavioDesenvolver)
