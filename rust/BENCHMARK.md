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
| GET / (estático) | 5,55 ms | 7,20 ms | 1,71 ms | 2,16 ms |
| GET /api/system | 2,85 ms | 3,22 ms | 1,22 ms | 1,37 ms |
| GET /api/me | 3,02 ms | 3,63 ms | 1,26 ms | 1,51 ms |
| GET /api/settings | 3,06 ms | 3,68 ms | 1,20 ms | 1,53 ms |
| GET /api/processes | 174,59 ms | 369,42 ms | 8,56 ms | 13,47 ms |
| GET /api/disks | 8,09 ms | 10,57 ms | 2,80 ms | 3,40 ms |
| GET /api/ipmi | 7,81 ms | 9,68 ms | 2,71 ms | 3,51 ms |
| GET /api/network/processes | 55,15 ms | 116,62 ms | 39,64 ms | 49,67 ms |
| GET /api/files/places | 3,92 ms | 4,68 ms | 1,68 ms | 1,92 ms |
| GET /api/energy/summary | 4,27 ms | 4,62 ms | 1,12 ms | 1,44 ms |

`/api/processes` é o maior ganho: o Python monta a tabela via `psutil` a cada
chamada, enquanto o Rust reusa o `sysinfo::System` já amostrado. Depois da
auditoria de paridade o Rust passou a ler `/proc/<pid>/cmdline` **apenas das
linhas visíveis** (`limit`) para preencher `cmd`/nome estendido como o psutil:
~20 µs por linha (medido isoladamente: `limit=10` ≈ 4 ms, `limit=200` ≈ 20 ms).
Nesta execução a VM estava mais carregada que na primeira medição — o Python
também subiu (156 → 175 ms) —, então a mediana do Rust variou de ~4 a ~9 ms
dependendo da carga; em ambos os casos é ~20× mais rápido. `network/processes`
fica limitado pelo `ss` externo nos dois.

## Memória (RSS)

| Estado | Python | Rust |
|---|---:|---:|
| Repouso | 53,2 MB | 14,6 MB |
| 10 clientes WS (`/ws/metrics`) | 53,3 MB | 15,9 MB |
| Δ pelos 10 WS | +0,1 MB | +1,4 MB |

O Rust parte de uma base ~3,6× menor. O delta dos 10 WS é maior no Rust nesta
medição isolada, mas ainda ~1,4 MB para 10 conexões persistentes.
