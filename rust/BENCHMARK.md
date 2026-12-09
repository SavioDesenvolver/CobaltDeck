# Benchmark Python ↔ Rust

Medição em uma VM Linux (mesmo host, mesmos dados semeados, `PANEL_HOST=127.0.0.1`,
fixtures `PANEL_MOCK_IPMI`/`PANEL_MOCK_DISKS`). Números **indicativos**: variam
com CPU, carga e ferramentas externas (`ss`, `psutil`).

Comando:

```bash
PANEL_PYTHON=/tmp/opencode/cobaltdeck-venv/bin/python python3 rust/tests/benchmark.py
```

## Latência (25 amostras; mediana e p95)

| Rota | Python mediana | Python p95 | Rust mediana | Rust p95 |
|---|---:|---:|---:|---:|
| GET / (estático) | 6,80 ms | 7,74 ms | 2,14 ms | 2,57 ms |
| GET /api/system | 3,19 ms | 4,14 ms | 1,55 ms | 1,79 ms |
| GET /api/me | 3,84 ms | 4,73 ms | 1,35 ms | 1,52 ms |
| GET /api/settings | 3,68 ms | 4,24 ms | 1,32 ms | 1,49 ms |
| GET /api/processes | 156,50 ms | 203,82 ms | 3,79 ms | 4,68 ms |
| GET /api/disks | 4,39 ms | 5,86 ms | 1,69 ms | 1,83 ms |
| GET /api/ipmi | 4,53 ms | 5,39 ms | 1,61 ms | 1,86 ms |
| GET /api/network/processes | 49,00 ms | 55,12 ms | 45,93 ms | 48,39 ms |
| GET /api/files/places | 4,80 ms | 5,38 ms | 1,95 ms | 2,25 ms |
| GET /api/energy/summary | 5,05 ms | 5,55 ms | 1,39 ms | 1,56 ms |

`/api/processes` é o maior ganho: o Python monta a tabela via `psutil` a cada
chamada, enquanto o Rust reusa o `sysinfo::System` já amostrado. `network/processes`
fica limitado pelo `ss` externo nos dois.

## Memória (RSS)

| Estado | Python | Rust |
|---|---:|---:|
| Repouso | 53,4 MB | 14,5 MB |
| 10 clientes WS (`/ws/metrics`) | 53,5 MB | 15,7 MB |
| Δ pelos 10 WS | +0,1 MB | +1,2 MB |

O Rust parte de uma base ~3,7× menor. O delta dos 10 WS é maior no Rust nesta
medição isolada, mas ainda ~1,2 MB para 10 conexões persistentes.
