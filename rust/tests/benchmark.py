#!/usr/bin/env python3
"""Benchmark Python ↔ Rust do CobaltDeck.

Mede, no MESMO host e com os MESMOS dados semeados:
- latência (mediana e p95) das rotas principais;
- RSS do processo em repouso;
- RSS com 10 clientes WebSocket (/ws/metrics) conectados.

Uso: PANEL_PYTHON=/tmp/opencode/cobaltdeck-venv/bin/python \
       python3 rust/tests/benchmark.py
"""
import json
import os
import shutil
import statistics
import subprocess
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import paridade as P  # noqa: E402  (reusa seed/porta/login/WS)


def rss_kb(pid: int) -> int:
    try:
        for linha in Path(f"/proc/{pid}/status").read_text().splitlines():
            if linha.startswith("VmRSS:"):
                return int(linha.split()[1])
    except OSError:
        pass
    return 0


def req_any(porta: int, path: str, cookie: str) -> int:
    """GET cru (não assume JSON) para medir qualquer rota, inclusive `/`."""
    r = urllib.request.Request(f"http://127.0.0.1:{porta}{path}")
    r.add_header("Cookie", cookie)
    try:
        with urllib.request.urlopen(r, timeout=15) as resp:
            resp.read()
            return resp.status
    except urllib.error.HTTPError as exc:
        exc.read()
        return exc.code


def medir(fn, n: int = 25, warm: int = 3) -> tuple[float, float]:
    for _ in range(warm):
        fn()
    vals = []
    for _ in range(n):
        t = time.perf_counter()
        fn()
        vals.append((time.perf_counter() - t) * 1000.0)
    vals.sort()
    p95 = vals[min(len(vals) - 1, int(len(vals) * 0.95))]
    return statistics.median(vals), p95


def seed(d: Path) -> None:
    shutil.rmtree(d, ignore_errors=True)
    d.mkdir(parents=True)
    P.seed_energy(d)
    (d / "settings.json").write_text(json.dumps({
        "power_idle_w": 15.0, "power_max_w": 65.0, "resolve_dns": True,
        "beta_media_drives": True, "energy_price_per_kwh": 0.85,
        "energy_currency": "R$",
    }))
    (d / "users.json").write_text(json.dumps({"dev": {"accent": "#36d6c0"}}))


def main() -> int:
    py_dir = Path("/tmp/opencode/bench-py")
    rs_dir = Path("/tmp/opencode/bench-rust")
    seed(py_dir)
    seed(rs_dir)
    ipmi = Path("/tmp/opencode/bench-ipmi.json")
    ipmi.write_text(json.dumps(P.MOCK_IPMI))
    disks = Path("/tmp/opencode/bench-disks.json")
    disks.write_text(json.dumps(P.MOCK_DISKS))

    py_port, rs_port = P._porta_livre(), P._porta_livre()
    while rs_port == py_port:
        rs_port = P._porta_livre()
    env = {
        **os.environ, "PANEL_DEV_AUTH": "dev:dev", "PANEL_HOST": "127.0.0.1",
        "PANEL_MOCK_IPMI": str(ipmi), "PANEL_MOCK_DISKS": str(disks),
    }
    py_bin = os.environ.get("PANEL_PYTHON", "/tmp/opencode/cobaltdeck-venv/bin/python")
    py = subprocess.Popen(
        [py_bin, str(P.RAIZ / "run.py")],
        env={**env, "PANEL_PORT": str(py_port), "PANEL_DATA_DIR": str(py_dir)},
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    rs = subprocess.Popen(
        [str(P.RAIZ / "rust" / "target" / "release" / "cobaltdeck")],
        env={**env, "PANEL_PORT": str(rs_port), "PANEL_DATA_DIR": str(rs_dir)},
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    try:
        assert P._espera_porta(py_port), "backend Python não subiu"
        assert P._espera_porta(rs_port), "backend Rust não subiu"
        py_ck, rs_ck = P.login(py_port), P.login(rs_port)

        rotas = [
            ("GET / (estático)", "/"),
            ("GET /api/system", "/api/system"),
            ("GET /api/me", "/api/me"),
            ("GET /api/settings", "/api/settings"),
            ("GET /api/processes", "/api/processes?sort=cpu&limit=60"),
            ("GET /api/disks", "/api/disks"),
            ("GET /api/ipmi", "/api/ipmi"),
            ("GET /api/network/processes", "/api/network/processes"),
            ("GET /api/files/places", "/api/files/places"),
            ("GET /api/energy/summary", "/api/energy/summary"),
        ]

        print("| Rota | Python mediana (ms) | Python p95 | Rust mediana (ms) | Rust p95 |")
        print("|---|---:|---:|---:|---:|")
        for nome, path in rotas:
            fn_py = lambda p=path: req_any(py_port, p, py_ck)  # noqa: E731
            fn_rs = lambda p=path: req_any(rs_port, p, rs_ck)  # noqa: E731
            py_med, py_p95 = medir(fn_py)
            rs_med, rs_p95 = medir(fn_rs)
            print(f"| {nome} | {py_med:.2f} | {py_p95:.2f} | {rs_med:.2f} | {rs_p95:.2f} |")

        # RSS em repouso (depois do login e das medições).
        time.sleep(1.0)
        py_rss, rs_rss = rss_kb(py.pid), rss_kb(rs.pid)

        # 10 clientes WS /ws/metrics simultâneos.
        socks_py, socks_rs = [], []
        for _ in range(10):
            s, st = P._ws_abrir(py_port, py_ck, path="/ws/metrics")
            assert st == 101, f"WS Python: {st}"
            P._ws_ler_json(s)
            socks_py.append(s)
            s, st = P._ws_abrir(rs_port, rs_ck, path="/ws/metrics")
            assert st == 101, f"WS Rust: {st}"
            P._ws_ler_json(s)
            socks_rs.append(s)
        time.sleep(2.0)
        py_rss_ws, rs_rss_ws = rss_kb(py.pid), rss_kb(rs.pid)
        for s in socks_py + socks_rs:
            s.close()

        print()
        print("| Estado | Python RSS | Rust RSS |")
        print("|---|---:|---:|")
        print(f"| Repouso | {py_rss / 1024:.1f} MB | {rs_rss / 1024:.1f} MB |")
        print(f"| 10 clientes WS | {py_rss_ws / 1024:.1f} MB | {rs_rss_ws / 1024:.1f} MB |")
        print(f"| Δ por 10 WS | {(py_rss_ws - py_rss) / 1024:.1f} MB | "
              f"{(rs_rss_ws - rs_rss) / 1024:.1f} MB |")
        return 0
    finally:
        for proc in (py, rs):
            proc.terminate()
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()


if __name__ == "__main__":
    sys.exit(main())
