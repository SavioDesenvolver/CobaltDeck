# Cobertura de testes — `tests/` (Python) ↔ Rust

A suíte pytest original exercita a lógica internamente (TestClient + imports).
No Rust, o equivalente é dividido entre **testes unitários** (`cargo test`,
funções puras e serviços) e o **harness de paridade** (`rust/tests/paridade.py`,
contrato HTTP/WS observável). Esta tabela mapeia cada arquivo de teste.

| `tests/` Python | Equivalente no Rust |
|---|---|
| `test_api.py::test_requires_login` | paridade: `401 nos mesmos endpoints protegidos` (mesma lista de rotas) |
| `test_api.py::test_bad_password` | `auth::tests::dev_auth_credentials_and_lengths` + paridade de login/429 |
| `test_api.py::test_index_and_headers` | paridade: `segurança: cabeçalhos do / idênticos` e `de /api idênticos` (CSP, nosniff, frame, referrer, no-store) |
| `test_api.py::test_overview_data` | paridade: `/api/system` idêntico + WS de métricas |
| `test_api.py::test_processes` | paridade: `processes: mesmas chaves/tipos de linha` |
| `test_api.py::test_disks_and_network` | `disks::tests::*`, `netproc::tests::*` + paridade de `/api/disks` e rede por processo |
| `test_api.py::test_settings` | `settings::tests::*` + paridade de `/api/settings` e das mensagens de erro |
| `test_api.py::test_websocket_rejects_anonymous` | paridade: handshake WS sem sessão rejeitado com 403 |
| `test_api.py::test_accent_is_saved_per_user` | `settings::tests::user_prefs_accent_roundtrip` + paridade de `/api/preferences` |
| `test_api.py::test_accent_differs_between_users` | idem (persistência por usuário no `users.json`) |
| `test_api.py::test_forbidden_group_is_reported` | `auth::tests::*` (PAM/grupos) + mensagem 403 replicada em `authenticate` |
| `test_api.py::test_files_and_transfers_api` | `files::tests::*`, paridade de arquivos e de transferências |
| `test_api.py::test_terminal_websocket_rejects_anonymous` | paridade: `terminal: sem sessão rejeitado com 403 nos dois` |
| `test_api.py::test_media_beta_gate_and_mock_devices` | `media::tests::*` + paridade da seção `media` (gate 403, inventário mock) |
| `test_api.py::test_media_job_enqueue_uses_background_thread` | rotas usam `spawn_blocking`; paridade enfileira job real de `lto/list` |
| `test_api.py::test_ipmi_api` | `ipmi::tests::service_with_mock_fixture` + paridade de `/api/ipmi` e ventoinha |
| `test_disks.py` | `disks::tests`: kinds/standalone, mdadm (degradado), zfs, btrfs, smart, parse de `ss`, inventário com fixture |
| `test_energy.py` | `energy::tests`: agregações dia/mês/ano/semana, perfil por hora/pico, integração, fechamento de hora, lacunas, retenção, flush; paridade de `/api/energy/*` |
| `test_files_transfers.py` | `files::tests` (mime, listagem, ops locais) + `mounts::tests` (URIs FTP, MLSD/LIST) + paridade de transferências locais e FTP |
| `test_ipmi.py` | `ipmi::tests`: parsers (mc-info/DCMI/sensores), mock/fan state, perfil desconhecido exige escolha, corrente não vira watts |
| `test_media.py` | `media::tests`: validação de dispositivos, parsers, membros/limites, rótulo, escape de nome, flags seguras, cópia de ISO, drenagem de pipe; paridade de erros e inventário |

## Cobertura adicional de contrato HTTP (além do pytest)

O harness também cobre comportamentos que o `tests/` original não exercita
diretamente, mas que o navegador consome:

- 401 nos mesmos 9 endpoints protegidos;
- cabeçalhos de segurança do `/` e de `/api` (incluindo `Cache-Control: no-store`);
- matriz de roteamento (404/405) por método em rota inexistente e em rota só
  de escrita, com `Allow: GET, HEAD` e JSON `{"detail": …}`;
- entrega de estáticos (`/css/style.css`, `/js/app.js`) e `HEAD`;
- validação de corpo no formato do FastAPI/Pydantic (71 casos: `missing`,
  `string_type`, `float_parsing`, `bool_parsing`, `int_from_float`,
  `list_type`, `model_attributes_type` e `json_invalid` com as mensagens e
  posições do decoder do CPython);
- frontend byte a byte: TODOS os arquivos de `static/` comparados por
  SHA-256/status/Content-Type/HEAD nos dois backends + recursos do
  `index.html`;
- `GET /ws/terminal` e `/ws/metrics` via HTTP (sem upgrade) → 404 JSON.

## Como rodar

```bash
# unitários Rust
cargo test --locked --manifest-path rust/Cargo.toml

# contrato HTTP/WS contra o Python (precisa do venv)
cargo build --release --locked --manifest-path rust/Cargo.toml
/caminho/do/venv/bin/python rust/tests/paridade.py

# benchmark comparativo
PANEL_PYTHON=/tmp/opencode/cobaltdeck-venv/bin/python python3 rust/tests/benchmark.py
```

Observação: os testes Python usam `monkeypatch` de funções internas; no Rust o
equivalente é a injeção por ambiente/fixture (`PANEL_MOCK_IPMI`,
`PANEL_MOCK_DISKS`, `PANEL_MOCK_MEDIA`) e o harness observando o contrato
externo — que é o que o frontend consome.

O harness usa dados, certificados, montagens e portas temporárias em loopback.
`PANEL_RUST_BIN` permite indicar outro binário local, por exemplo o de debug.
