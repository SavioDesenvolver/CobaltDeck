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

### Fase 2 — coletores pesados

- [ ] PAM real (crates `pam`/`rpassword` alternativas; derivação do grupo via `getgrouplist`)
- [ ] Discos: lsblk JSON + mdadm + ZFS (`zpool list -j`) + Btrfs + LVM + SMART (cache 10 min)
- [ ] IPMI: parser de `ipmitool sensor`/`mc info`/`dcmi`, agrupamento de PSUs,
      controle de ventoinha (perfis Dell/Supermicro/Intel/ASRock/hwmon PWM)
- [ ] Rede por processo (`ss -tinp` + DNS reverso com cache)

### Fase 3 — recursos de interação

- [ ] Gerenciador de arquivos (browse/upload/download/mkdir/rename/delete + chown)
- [ ] Montagens SMB/FTP e transferências em background
- [ ] Terminal PTY por WebSocket (crate `portable-pty` ou `libc::openpty`)
- [ ] Mídias LTO/CD-DVD (beta) e TLS nativo (rustls)

### Fase 4 — paridade e entrega

- [ ] Paridade de testes com `tests/` do Python
- [ ] Benchmark comparativo (memória sob 10 clientes WS, latência das rotas)
- [ ] `deploy/install-rust.sh`, unit systemd e migração de dados existentes

## Rodar (Fase 1)

```bash
cd rust
PANEL_DEV_AUTH=usuario:senha PANEL_PORT=9443 PANEL_HOST=127.0.0.1 \
  cargo run --release
# abre http://127.0.0.1:9443 — o mesmo frontend, agora servido pelo Rust
```

Testes: `cargo test` (agregações do contador de energia em paridade com o Python).

## Observações de desenho

- `Sample` (metrics.rs) e os endpoints de energia produzem exatamente o mesmo
  JSON do backend Python — qualquer divergência é bug de migração.
- O amostrador mantém um `sysinfo::System` próprio (CPU/RAM/rede) e um
  compartilhado para processos (`Arc<Mutex<System>>`), atualizado a cada 1 s;
  `/api/processes` só lê, sem custo de refresh na request.
- O contador de energia guarda o preço do kWh em cada balde: mudar a tarifa
  não reescreve o histórico (mesma semântica do Python).
