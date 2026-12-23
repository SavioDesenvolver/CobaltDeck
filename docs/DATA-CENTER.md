# Data Center Mode — arquitetura e operação

> Documento de referência do recurso multi-Node do CobaltDeck.
> O modo single-server continua sendo o padrão; nada aqui é obrigatório para
> quem administra um único servidor.

## 1. Princípio central

- **Data Center Mode OFF por padrão.** Sem Agent, sem Nodes remotos e sem
  dependências novas para o modo single-server.
- Ativar/desativar o modo **não apaga** Nodes, configurações, credenciais,
  eventos ou históricos.
- O Master **sempre monitora a si mesmo** como Node `local`, sem Agent.
- Cada Node é independente: um Node offline não bloqueia os demais.
- Nada de shell ou URL arbitrária. Operações são tipadas, validadas no backend
  e auditadas. Interfaces não implementadas aparecem como **indisponíveis com
  motivo explícito**, nunca como simuladas.
- Autorização é aplicada no backend (`viewer`/`operator`/`admin`); o frontend
  apenas esconde o que já está bloqueado.

## 2. Arquitetura

| Componente | Papel |
|---|---|
| **Master** (`cobaltdeck`) | Axum/Tokio, serve a UI, persiste o inventário, fala com conectores e recebe o push dos Agents |
| **Agent** (`cobaltdeck-agent`) | binário separado do mesmo crate; coleta real e faz **push HTTPS** ao Master |
| **Frontend** | HTML/CSS/JS puro em `static/js/infrastructure.js` + `static/css/infrastructure.css` |
| **Persistência** | JSON/JSONL atômico em `DATA_DIR`; sem banco de dados |
| **Contratos** | `/api/*` sem versão; novas rotas em `/api/v1/infrastructure/*` (extras Rust-only) |
| **Paridade** | Python ↔ Rust com **277 checagens**; o `static/` é servido byte a byte igual |

Consequências:

- A configuração do Data Center **não entra em `settings.json`** para não
  quebrar a paridade de `/api/settings`.
- No backend Python as rotas `/api/v1/infrastructure/*` retornam 404; a seção
  **Servidores** fica oculta e o modo single-server não muda.
- Toda escrita usa `atomic_write_json`; arquivo corrompido é preservado como
  `.corrupt-<timestamp>` antes de voltar aos padrões em memória.

## 3. Modelo de domínio

Conceitos separados, sem confundir conectividade, energia e disponibilidade:

- **Node** — servidor gerenciado. `local` é sintético (o próprio Master);
  remotos exigem Agent ou um conector de API (Proxmox/Redfish).
- **Connection** — método de comunicação/credencial do Node: Docker, Proxmox,
  libvirt, IPMI, Redfish e Wake-on-LAN.
- **Capability** — recurso declarado pelo Agent (`monitor`, `storage`,
  `network`, `hardware`, `vms`, `containers`, `power`, `console`).
- **Metric** — snapshots reais do Agent em ring de 360 pontos por Node. O ring
  é mantido em memória; eventos e auditoria são persistentes.
- **Workload** — container Docker ou VM/LXC (Proxmox/libvirt), com runtime,
  estado, recursos e console indisponível quando aplicável.
- **Operation** — ação tipada de ciclo de vida, validada e auditada. Em Node
  remoto, operações Docker são entregues ao Agent no próximo push.
- **Event** — registro operacional persistente, com retenção configurável.
- **Export Job** — regra de exportação JSON/CSV/Prometheus, manual ou agendada.
- **Provisioning** — metadados não secretos da admissão de um servidor: método
  (`ssh` ou `imported`), usuário/porta SSH, se o Agent foi instalado, painel
  existente encontrado, resumo de configurações lidas e contagem de servidores
  importados. Credenciais SSH nunca são persistidas.
- **Role** — `viewer`, `operator` ou `admin`, por usuário autenticado.

## 4. Persistência e retenção

### `DATA_DIR/infrastructure.json`

```json
{
  "version": 1,
  "enabled": false,
  "settings": { "poll_secs": 10, "stale_after_secs": 35, "retention_hours": 168 },
  "nodes": [
    {
      "id": "nd_7f3a1c20",
      "kind": "remote",
      "name": "r630",
      "address": "10.0.0.20",
      "platform": "linux",
      "enabled": true,
      "capabilities": [],
      "agent": { "version": null, "last_seen": null },
      "connections": {},
      "provisioning": {
        "method": "ssh",
        "ssh_user": "admin",
        "ssh_port": 22,
        "provisioned_at": 0,
        "panel_found": true,
        "panel_path": "/opt/painel",
        "panel_service": "active",
        "panel_settings": { "energy_currency": "BRL" },
        "imported_nodes": 1,
        "agent_installed": true,
        "last_error": null
      },
      "created_at": 0,
      "updated_at": 0
    }
  ],
  "enrollments": [],
  "roles": {},
  "local_connections": {},
  "export_jobs": []
}
```

- O Node `local` **não é persistido**: é sintetizado a cada resposta a partir do
  sampler/`system_info` atuais.
- Arquivo ausente → criado com `enabled: false`. Arquivo inválido → cópia
  `.corrupt-<ts>`; nunca apagamos silenciosamente um inventário existente.
- `roles` vazio preserva o comportamento anterior: todo usuário autenticado é
  administrador. Com mapa explícito, usuários não listados recebem `viewer` e
  sempre deve existir ao menos um `admin`.
- Segredos de conexão (`token_secret`, `password`, `secure_password`) e o token
  de destino das exportações são gravados apenas como `*_enc`.

### Chave e segredos

- Chave de 32 bytes em `DATA_DIR/infrastructure.key`, fora do JSON, criada com
  modo `0600` (Unix).
- Cifra autenticada **ChaCha20-Poly1305**, nonce aleatório por valor. A chave
  errada falha na decifragem; o texto puro nunca aparece em respostas, logs,
  auditoria ou no arquivo.
- O token permanente do Agent fica **somente como hash** no Master.
- Enrollment guarda apenas `token_hash`, `expires_at` e `node_id`, com TTL de
  15 minutos e uso único.
- Credenciais SSH (senha, chave privada, passphrase e senha sudo) existem só em
  memória durante a requisição e em arquivos temporários `0600` dentro de
  `DATA_DIR/.provision-*`, removidos no `Drop`; nunca entram no JSON, logs,
  auditoria ou linha de comando.
- `DATA_DIR/infrastructure_known_hosts` (0600) persiste as chaves de host SSH
  aceitas (`StrictHostKeyChecking=accept-new`), permitindo detectar mudanças
  posteriores.

### Eventos e auditoria

- Eventos operacionais: `DATA_DIR/infrastructure_events.jsonl`, sem segredos.
  Rotação por tamanho (4 MiB) e filtro por `retention_hours` na leitura.
- Auditoria administrativa: `DATA_DIR/infrastructure_audit.jsonl`, rotação por
  tamanho (2 MiB). Contém ator, ação, Node, horário, resultado e detalhes não
  sensíveis.
- `GET /events` é visível para todos os papéis; `GET /audit` exige `admin`.

## 5. Status derivado

O status do Node **não é gravado**; é calculado:

- Node `local` → `online`.
- Node remoto desabilitado → `disabled`.
- Sem `last_seen` → `unknown`.
- `last_seen` dentro de `stale_after_secs` → `online`.
- Até 3× `stale_after_secs` → `degraded` (dados velhos).
- Acima disso → `offline`.

Energia é um eixo separado. `/power` devolve:

- `os_status` / `connection_status` — conectividade e presença do Agent;
- `power_status` — `on`, `off` ou `unknown` obtido por IPMI/Redfish;
- `method` — `redfish`, `ipmi`, `wol` ou `none`;
- `actions` — apenas ações suportadas pelo método configurado;
- `wol` — MAC/broadcast e se há senha SecureOn configurada.

Wake-on-LAN não lê o estado de energia: quando só há WoL, `power_status` fica
`unknown` e o motivo é explícito.

## 6. API completa

Rotas administrativas exigem sessão. Rotas do Agent usam token próprio.

| Método | Rota | Autorização | Descrição |
|---|---|---|---|
| GET | `/api/v1/infrastructure/config` | viewer | config, contagem de Nodes e `access` do usuário |
| PATCH | `/api/v1/infrastructure/config` | admin | liga/desliga e ajusta poll/stale/retenção |
| GET | `/api/v1/infrastructure/access` | admin | papéis configurados e papel atual |
| PATCH | `/api/v1/infrastructure/access` | admin | atualiza mapa/papel; protege o último admin |
| GET | `/api/v1/infrastructure/overview` | viewer | consolidado absoluto + totais |
| GET | `/api/v1/infrastructure/events?limit=N` | viewer | eventos recentes com retenção |
| GET | `/api/v1/infrastructure/audit?limit=N` | admin | auditoria administrativa |
| GET | `/api/v1/infrastructure/export/download?format=&nodes=` | viewer | download JSON/CSV/Prometheus |
| GET | `/api/v1/infrastructure/metrics/prometheus` | viewer | métricas no formato Prometheus |
| GET | `/api/v1/infrastructure/export-jobs` | viewer | regras de exportação sem segredos |
| POST | `/api/v1/infrastructure/export-jobs` | admin | cria regra |
| PATCH | `/api/v1/infrastructure/export-jobs/{id}` | admin | edita regra |
| DELETE | `/api/v1/infrastructure/export-jobs/{id}` | admin | remove regra |
| POST | `/api/v1/infrastructure/export-jobs/{id}/run` | operator | executa agora |
| GET | `/api/v1/infrastructure/nodes` | viewer | Node local + remotos com status |
| POST | `/api/v1/infrastructure/nodes` | admin | cadastra Node remoto |
| POST | `/api/v1/infrastructure/nodes/provision` | admin | instala o Agent por SSH e importa dados de um painel existente |
| GET | `/api/v1/infrastructure/nodes/{id}` | viewer | detalhe |
| PATCH | `/api/v1/infrastructure/nodes/{id}` | admin | edita nome/endereço/plataforma/estado/conexões |
| DELETE | `/api/v1/infrastructure/nodes/{id}` | admin | remove cadastro (não o histórico) |
| GET | `/api/v1/infrastructure/nodes/{id}/connections` | viewer | conexões públicas (`configured`, sem segredos) |
| POST | `/api/v1/infrastructure/nodes/{id}/enrollment` | admin | gera enrollment de uso único |
| POST | `/api/v1/infrastructure/nodes/{id}/test-connection` | admin | testa o último contato real |
| GET | `/api/v1/infrastructure/nodes/{id}/capabilities` | viewer | capacidades declaradas |
| GET | `/api/v1/infrastructure/nodes/{id}/metrics?limit=N` | viewer | ring de 1–360 pontos |
| GET | `/api/v1/infrastructure/nodes/{id}/workloads` | viewer | containers/VMs do Node |
| POST | `/api/v1/infrastructure/nodes/{id}/operations` | operator | ação tipada de workload |
| GET | `.../workloads/{runtime}/{workload_id}/logs?tail=N` | viewer | logs Docker (1–1000 linhas) |
| GET | `.../workloads/{runtime}/{workload_id}/console` | viewer | sempre `available:false` com motivo |
| GET | `/api/v1/infrastructure/nodes/{id}/power` | viewer | estado de energia e ações |
| POST | `/api/v1/infrastructure/nodes/{id}/power` | operator | ação de energia tipada |
| GET | `/api/v1/infrastructure/agent/master` | admin | protocolo, TTL e fingerprint TLS |
| POST | `/api/v1/infrastructure/agent/enroll` | token de enrollment | primeiro contato do Agent |
| POST | `/api/v1/infrastructure/agent/ingest` | Bearer do Agent | push de snapshot |

Regras gerais:

- Corpo máximo de 256 KiB em todas as rotas do módulo.
- Erros seguem `{"detail":"..."}`; códigos usam 400/401/403/404/409/429/500.
- Nenhuma rota aceita comando, shell ou URL arbitrária.
- `enabled` aceita apenas booleano; `poll_secs` 2–3600, `stale_after_secs`
  5–86400 e `retention_hours` 1–8760.
- `name`: 1–64 caracteres sem controles; `address`: 1–255 sem espaços nem
  `://`; endereço duplicado é recusado.
- `POST /nodes/provision` aceita `address`, `ssh_port`, `ssh_user`, `password`
  ou `private_key`/`key_passphrase`, `sudo_password` opcional (se vazio, usa a
  senha SSH no `sudo -S`), `name`, `platform` e `node_id` opcional para
  reinstalar em cadastro existente. Responde `{node, probe}` em sucesso; em
  falha de instalação responde 502 com `{detail, node_id, node}`, mantendo o
  cadastro para nova tentativa.
- O Node `local` só permite alterar `connections`.
- Remover um Node não apaga eventos/auditoria.

## 7. Conexões e segurança

Todas as conexões são validadas no backend antes de serem persistidas.

### Provisionamento automático por SSH

- O Master executa o OpenSSH do sistema (`ssh`) com argumentos fixos e opções
  que desabilitam agente, X11, encaminhamentos e `LocalCommand`; usa
  `StrictHostKeyChecking=accept-new` com `infrastructure_known_hosts` próprio e
  `UserKnownHostsFile` isolado.
- Host, usuário, porta e segredos são validados antes: sem caracteres de
  controle, sem opções disfarçadas de host/usuário e porta 1–65535. Scripts
  remotos, binário do Agent e token de enrollment vão por **stdin**; segredos
  nunca aparecem em `argv`.
- Senha SSH e passphrase usam `SSH_ASKPASS` com arquivo temporário `0600`;
  chave privada também fica em arquivo temporário `0600`. Tudo é removido no
  `Drop`, inclusive em timeout; o processo SSH é encerrado ao expirar.
- O diagnóstico remoto roda como root quando o login já é root, ou via
  `sudo -n`/`sudo -S` (senha em stdin; se `sudo_password` não for informado,
  usa a mesma senha SSH). Ele exige Linux e systemd,
  confere arquitetura compatível com o Agent do Master e procura CobaltDeck em
  `/opt/painel`, `/var/lib/painel` e `painel.service`.
- Se encontrar um painel existente, lê apenas `settings.json` (resumo de
  campos não secretos) e `infrastructure.json` (servidores remotos: nome,
  endereço, plataforma e estado habilitado), com limite de 1 MiB por arquivo.
  Não lê nem copia segredos, conexões ou tokens; servidores importados são
  deduplicados por endereço e marcados com `provisioning.method = "imported"`.
- O install script envia o Agent por stdin, confere o fingerprint TLS do
  Master, instala em `/opt/painel/cobaltdeck-agent`, cria o usuário de serviço,
  faz o primeiro enrollment via `--once --reenroll` e ativa
  `cobaltdeck-agent.service`. Em falha, remove o upload temporário remoto.
- A URL do Master vem de `PANEL_PUBLIC_URL` (HTTPS) ou do cabeçalho `Host`
  quando o Master está em TLS; o fingerprint vem de
  `PANEL_AGENT_MASTER_FINGERPRINT` ou de `PANEL_TLS_CERT`. Sem HTTPS o
  provisionamento é recusado com mensagem explícita.
- A operação inteira é auditada (`node.provision`, `node.agent.installed`,
  `enrollment.create`) e eventos de sucesso/falha são persistidos sem segredos.

### Docker

- Cliente HTTP próprio sobre **socket Unix**, sem expor o socket pela rede.
- Socket deve ser caminho absoluto, sem `..` e sem caracteres de controle.
- Ações permitidas: `start`, `stop`, `restart`, `pause`, `unpause`.
- No Node local o Master executa direto. Em Node remoto, a operação entra numa
  fila tipada (máximo 64) entregue no próximo push do Agent; o Agent só executa
  Docker com ID validado.
- Em Node remoto, o campo `socket` do Master é apenas informativo: o Agent usa
  o socket local configurado por `PANEL_AGENT_DOCKER_SOCKET`. O campo `enabled`
  no Master é o que autoriza/listar e operar containers naquele Node.
- Logs são suportados apenas para Docker local nesta versão. Para remoto a API
  responde `available:false` com motivo.

### Proxmox VE

- API HTTPS oficial com token `user@realm!tokenid` e segredo cifrado.
- URL exige `https://`, sem usuário/senha, path, query ou fragmento; CA
  adicional em PEM é opcional.
- Inventário: nós do cluster (limite defensivo de 32), VMs QEMU, containers
  LXC, storage e tarefas recentes.
- Ciclo de vida: `start`, `stop`, `shutdown`, `reboot`; requer `cluster_node`,
  `vmid` e `kind` (`qemu`/`lxc`).
- O segredo é decifrado apenas em memória no momento da chamada.

### libvirt

- Somente no Node local, via `virsh` com argumentos fixos e URI allowlist:
  `qemu:///system`, `qemu:///session`, `lxc:///`, `xen:///`.
- Nomes de domínio validados; sem shell e sem texto do usuário virando comando.
- Lista domínios, storage pools/volumes e permite ciclo de vida.
- **libvirt remoto é explicitamente indisponível**: o Master não abre SSH nem
  socket libvirt de outro host. Use Proxmox via API ou execute no Node local.
  A UI mostra o motivo e não oferece ações enganosas.

### Energia

- **Redfish** via HTTPS com CA opcional; **IPMI** via `ipmitool` com senha por
  ambiente e interface `lan`/`lanplus`; **WoL** com magic packet UDP/9.
- `shutdown`, `reboot`, `off` e `reset` exigem `confirm:true`; `on` e `wol` são
  ações de recuperação.
- IPMI/Redfish nunca expõem credenciais em argumentos de processo, logs ou API.
- O sucesso de WoL depende de BIOS, NIC e rede; o retorno informa essa
  limitação em vez de prometer que a máquina ligou.

### Consoles

- VNC/SPICE não são abertos, proxiados nem expostos nesta versão.
- A rota de console sempre responde `available:false` com o motivo e registra
  `console.request` na auditoria. Nenhuma porta VNC/SPICE é aberta.
- A UI mostra “Console indisponível” em vez de simular um viewer.

## 8. Papéis e autorização

| Ação | viewer | operator | admin |
|---|:--:|:--:|:--:|
| Ler config/Nodes/overview/eventos/métricas/workloads/logs/power | ✓ | ✓ | ✓ |
| Baixar exportação e ver regras | ✓ | ✓ | ✓ |
| Executar operação de workload |  | ✓ | ✓ |
| Executar ação de energia |  | ✓ | ✓ |
| Executar regra de exportação |  | ✓ | ✓ |
| Cadastrar/editar/remover Node e conexões |  |  | ✓ |
| Instalar Agent automaticamente por SSH / testar contato |  |  | ✓ |
| Alterar config e papéis / ler auditoria |  |  | ✓ |
| Criar/editar/remover regra de exportação |  |  | ✓ |

Regras:

- Mapa `roles` vazio → **todos admin** (compatibilidade com instalações
  anteriores).
- Mapa explícito → usuários não listados são `viewer`; sem admin o PATCH é
  recusado.
- `GET /config` devolve `access: {user, role}` para a UI ajustar os controles,
  mas o backend é a barreira real.

## 9. Exportação

- Formatos: **JSON** (bundle versionado com Nodes, métricas e eventos), **CSV**
  (métricas) e **Prometheus** (`text/plain; version=0.0.4`).
- Download direto em `/export/download`, com `Content-Disposition` e
  `Content-Type` corretos.
- Regras persistidas em `export_jobs`:
  - `format`: `json`, `csv` ou `prometheus`;
  - `destination`: `download` ou `https`;
  - destino HTTPS validado (sem credenciais, query ou fragmento);
  - token Bearer opcional, cifrado em repouso e nunca devolvido;
  - `interval_secs` de 0 a 86400 (0 desliga o agendamento);
  - limite de 64 regras.
- O agendador do Master roda a cada **30 s** e executa apenas regras
  `enabled` cujo intervalo venceu. Falhas são registradas, não derrubam o
  processo.
- Entrega HTTPS tem timeout e **não segue redirecionamentos** (evita vazar o
  token para outro host ou rebaixar a conexão).
- A retenção de métricas/eventos é a configurada em `settings.retention_hours`.

## 10. Agent (push HTTPS)

- Segundo binário do mesmo crate (`cobaltdeck-agent`), publicado junto do
  Master.
- **Push HTTPS** ao Master; não abre porta de entrada, socket Docker remoto ou
  shell.
- Coleta real via `sysinfo`: CPU, RAM, swap, load, uptime, rede e filesystems.
- Valida certificado e, quando informado, o fingerprint SHA-256 do
  certificado do Master. O Agent usa TLS nativo (OpenSSL) para aceitar o
  autoassinado `CA:TRUE` gerado pelo instalador; o backend/updater continuam em
  `rustls`. Com o certificado fixado por fingerprint, o IP/hostname de acesso
  pode variar (outro endereço da máquina, NAT ou DNS interno) sem abrir mão da
  validação da cadeia; sem fingerprint, o hostname continua obrigatório. Não há
  `danger_accept_invalid_certs`.
- O token permanente fica cifrado no Node com ChaCha20-Poly1305 em `agent.json`
  (0600); a chave de 32 bytes fica em `/etc/cobaltdeck-agent/agent.key` (0600).
- Reconexão com backoff exponencial e jitter; `--once` faz um único push;
  `--reenroll` descarta o token cifrado.
- HTTP sem TLS só é aceito em loopback para testes, com
  `PANEL_AGENT_ALLOW_HTTP=1`.
- O Agent coleta Docker local quando disponível e executa operações Docker
  recebidas na fila; resultados voltam no snapshot e são auditados pelo Master.
- Variáveis: `PANEL_AGENT_DOCKER=0` desabilita Docker no Agent;
  `PANEL_AGENT_DOCKER_SOCKET` permite outro socket local.

Instalação automática pelo painel: em **Servidores → Adicionar servidor**,
informe o acesso SSH e o Master executa o provisionamento acima. O token de
enrollment é gerado e consumido na mesma operação, sem ser exibido.

Instalação manual alternativa (o painel gera o comando com token por `read -s`):

```bash
read -rsp 'Enrollment: ' PANEL_AGENT_ENROLL_TOKEN; echo
export PANEL_AGENT_ENROLL_TOKEN
sudo --preserve-env=PANEL_AGENT_ENROLL_TOKEN bash deploy/install-agent.sh \
  --master 'https://painel:9443' --node-id 'nd_...' --fingerprint '<sha256>'
```

O script valida o certificado antes do primeiro push, cria o usuário de serviço
`cobaltdeck-agent`, instala a unit systemd e deixa o serviço ativo sem
privilégios. `deploy/cobaltdeck-agent.service` usa `NoNewPrivileges`,
`ProtectSystem=strict`, `PrivateTmp` e `RestrictAddressFamilies`.

## 11. Interface

- Item **Servidores** oculto até a API responder `enabled: true`; no backend
  Python (404) permanece oculto.
- Toggle em **Configurações → Gerenciamento de servidores** (OFF por padrão),
  com confirmação ao desligar e aviso de preservação de servidores,
  configurações e históricos.
- Abas: **Servidores**, **Eventos**, **Exportação** e **Acesso**.
- **Adicionar servidor** abre um formulário simples com IP/hostname, usuário
  com sudo e senha; porta SSH, nome amigável, chave privada e senha sudo
  diferente ficam em **Opções avançadas** recolhidas. A lista mostra o botão
  **Configurar** em servidores remotos sem Agent. O enrollment manual não é
  exibido na UI (o endpoint permanece para automações avançadas).
- O resultado do provisionamento mostra hostname/sistema, se o Agent ficou
  ativo, se havia painel existente e quantos servidores/configurações foram
  importados. O detalhe do servidor exibe os metadados de instalação e a
  última falha, quando houver.
- Detalhe do servidor: **Resumo**, **Cargas**, **Armazenamento**, **Energia**,
  **Conexões**.
- Formulários completos de conexão (Docker, Proxmox, libvirt, IPMI, Redfish,
  WoL) em seções recolhíveis e de regras de exportação.
- Ações destrutivas pedem confirmação explícita; erros da API são mostrados sem
  fingir sucesso.
- A UI usa `access.role` para esconder controles; o backend sempre revalida.

## 12. Fases — status final

| Fase | Entrega | Status |
|---|---|---|
| **0/1** | Documento, branch, config OFF, persistência, API/CRUD, Node local, shell de UI | ✅ |
| **2** | Agent Rust com push HTTPS, enrollment, ingest, overview, stale/offline | ✅ |
| **3** | Docker: listar, detalhes, logs limitados, ciclo de vida auditado | ✅ |
| **4** | Proxmox API + libvirt: VMs/LXC, storage e ciclo de vida | ✅ |
| **5** | Console VNC/SPICE | ✅ indisponível explícito (sem proxy/token; nenhuma porta exposta) |
| **6** | Energia: IPMI, Redfish e WoL com estado separado | ✅ |
| **7** | Exportação JSON/CSV/Prometheus, jobs, agendamento e retenção | ✅ |
| **8** | Papéis viewer/operator/admin, auditoria, robustez e documentação | ✅ |
| **9** | Adicionar servidor por SSH: instala Agent e importa dados de painel existente | ✅ |

## 13. Testes e validação

### Automatizados

```bash
export PATH=/opt/rust/bin:$PATH CARGO_HOME=/opt/rust RUSTUP_HOME=/opt/rustup
cargo test --manifest-path rust/Cargo.toml --lib          # 15
cargo test --manifest-path rust/Cargo.toml --bin cobaltdeck # 149
cargo build --manifest-path rust/Cargo.toml --release --locked
```

Cobertura relevante:

- instalação nova OFF, Node local e proteção do Node local;
- ativação/desativação/reinício preservando Nodes e configurações;
- validação de nome/endereço/plataforma, duplicidade e limites de settings;
- status unknown/online/degraded/offline/disabled e reconexão do Agent;
- arquivo corrompido com backup sem derrubar o Master;
- enrollment de uso único, expiração, protocolo incompatível e rate limit;
- token do Agent só como hash, vinculado ao Node e ausente do JSON público;
- cifra/decifra de segredos, chave errada e arquivos `0600`;
- conexões rejeitando socket relativo/`..`, HTTP, credenciais embutidas, URI
  libvirt arbitrária e campos obrigatórios ausentes;
- papéis explícitos, usuário não listado como viewer e proteção do último admin;
- operações exigindo runtime/ação válidos e `confirm:true` para destrutivas;
- libvirt remoto recusado explicitamente;
- energia separando `os_status`/`power_status` e exigindo confirmação;
- eventos persistidos, limite e filtro de retenção;
- exportação cifrando token, validando HTTPS e protegendo o JSON público;
- provisionamento SSH: validação de host/usuário/porta/segredos, leitura e
  deduplicação de servidores/settings sem segredos, checagem de ambiente,
  mapeamento de erros, senha via `askpass` e nunca em `argv`, binário/token por
  `stdin`, limpeza de upload e de arquivos temporários em falha;
- cadastro provisionado persistido com metadados, importação deduplicada e
  atualização do Agent instalado;
- updater trocando `cobaltdeck-agent` ao lado do Master com backup `.bak` e
  preservando `static/` em layout de desenvolvimento;
- Docker (demux, stats, path injection), Proxmox, libvirt, IPMI/Redfish/WoL e
  formatos de exportação têm testes unitários próprios.

### Paridade Python ↔ Rust

```bash
PANEL_PYTHON=/tmp/opencode/cobaltdeck-venv/bin/python \
PANEL_TLS_CERT=/tmp/sem-cert.pem PANEL_TLS_KEY=/tmp/sem-key.pem \
python3 rust/tests/paridade.py
```

Resultado: **277/277**. As rotas v1 são extras Rust-only; o `static/` novo é
comparado byte a byte. O TLS é forçado a HTTP no harness porque o Python usa
`/etc/painel/tls` por padrão — isso não é bug de código.

### E2E em loopback

Servidor de teste em `PANEL_PORT=19444` com `PANEL_DEV_AUTH=dev:dev` e
`PANEL_DATA_DIR=/tmp/opencode/dc-e2e`, exercitando 43 verificações:

- config OFF/ON e preservação ao desativar;
- Node remoto, enrollment e operação remota enfileirada;
- Docker indisponível explícito (sem socket no ambiente de teste);
- IPMI com segredo cifrado e WOL/power sem hardware real;
- confirmação obrigatória e bloqueio de viewer;
- logs/console indisponíveis com motivo;
- eventos/auditoria e exportação JSON/CSV/Prometheus;
- jobs de exportação e token cifrado;
- frontend novo servido e remoção de Node preservando arquivo.

## 14. Limitações conhecidas

- **Consoles VNC/SPICE** não estão implementados; retornam indisponível por
  falta de proxy seguro com token temporário e revogação. Nenhuma porta é
  exposta.
- **libvirt remoto** não é executado: sem SSH/socket remoto. Use Proxmox via
  API ou operação local.
- **Logs de containers remotos** não são coletados pelo Agent nesta versão.
- **Power management** foi validado com testes unitários/mocks; IPMI, Redfish e
  WoL reais dependem de hardware, BIOS, NIC e rede do ambiente.
- **Provisionamento SSH** exige Linux com systemd no servidor remoto, OpenSSH no
  Master e HTTPS no Master. Foi validado com testes unitários e um `ssh`
  simulado, não contra hosts remotos reais; distribuições sem `apt-get`/`openssl`
  podem exigir instalação manual de pré-requisitos.
- **Proxmox** exige API HTTPS acessível pelo Master e token com escopo mínimo.
- **Métricas** ficam em ring de memória (360 pontos/Node); após reinício do
  Master o histórico curto recomeça. Eventos/auditoria permanecem em disco.
- O Agent executa apenas operações Docker; outros runtimes são recusados.
- Hardware real (IPMI/Redfish/Docker/Proxmox/libvirt) não estava disponível no
  ambiente de desenvolvimento; a validação usou mocks, fixtures e respostas
  explícitas de indisponibilidade.

## 15. Decisões registradas

- Persistência separada em `infrastructure.json`, não em `settings.json`.
- Rotas extras Rust-only em `/api/v1/infrastructure/*`.
- Agent por **push** HTTPS; token só como hash no Master e cifrado no Node.
- Segundo binário do mesmo crate (`cobaltdeck-agent`).
- Frontend em `static/js/infrastructure.js` + `static/css/infrastructure.css`,
  com ponte mínima `window.CD` no `app.js`.
- Docker por cliente HTTP Unix próprio, sem `bollard`; operações remotas por
  fila tipada no push do Agent.
- Proxmox direto do Master por HTTPS; libvirt local via `virsh` allowlist.
- Consoles indisponíveis explicitamente; sem SSH genérico, Podman ou abertura
  de VNC/SPICE.
- Energia sempre separada de conectividade e com confirmação para ações
  destrutivas.
- Exportações com download e destino HTTPS opcional, token cifrado e
  agendador de 30 s.
- Provisionamento automático usa o OpenSSH do sistema com argumentos fixos,
  segredos apenas em arquivos temporários/stdin e importa somente metadados não
  secretos do painel existente, sem sobrescrever dados.

## 16. Checklist de entrega

- [x] Data Center OFF por padrão; ativar/desativar preserva tudo.
- [x] Node local sintético e Nodes remotos com status derivado.
- [x] Agent Rust com coleta real, push HTTPS, fingerprint e reconexão.
- [x] Enrollment de uso único, token hash no Master e cifrado no Node.
- [x] CRUD de Nodes, conexões e credenciais cifradas.
- [x] Docker local/remoto com operações tipadas e logs locais.
- [x] Proxmox (inventário/ciclo de vida) e libvirt local.
- [x] Consoles com indisponibilidade explícita e auditoria.
- [x] IPMI/Redfish/WoL com estado separado e confirmação.
- [x] Eventos persistentes com retenção e auditoria administrativa.
- [x] Exportação JSON/CSV/Prometheus, jobs e agendamento.
- [x] Papéis viewer/operator/admin aplicados no backend.
- [x] Adicionar servidor por SSH instala o Agent automaticamente e importa dados de painel existente.
- [x] 164 testes Rust, paridade 277/277, release e E2E em loopback.
