"""Uso de rede por processo e destino das conexões TCP.

O psutil não informa bytes por processo. O `ss -tinp` informa bytes enviados e
recebidos por conexão TCP (com o PID dono), então a taxa vem da diferença entre
duas leituras. UDP não aparece nessa conta.
"""
from __future__ import annotations

import ipaddress
import re
import shutil
import socket
import subprocess
import threading
import time
from concurrent.futures import ThreadPoolExecutor

import psutil

_USERS_RE = re.compile(r'\("([^"]*)",pid=(\d+),fd=\d+\)')
_SENT_RE = re.compile(r"\bbytes_sent:(\d+)")
_RECV_RE = re.compile(r"\bbytes_received:(\d+)")


def _split_addr(text: str) -> tuple[str, int]:
    host, _, port = text.rpartition(":")
    host = host.strip("[]")
    host = host.split("%", 1)[0]
    try:
        return host, int(port)
    except ValueError:
        return host, 0


def is_local(ip: str) -> bool:
    try:
        return ipaddress.ip_address(ip).is_loopback
    except ValueError:
        return False


def parse_ss(text: str) -> list[dict]:
    """Interpreta a saída de `ss -H -t -i -n -p`; linhas recuadas continuam a conexão anterior."""
    blocks: list[str] = []
    for line in text.splitlines():
        if not line.strip():
            continue
        if line[0].isspace() and blocks:
            blocks[-1] += " " + line.strip()
        else:
            blocks.append(line.strip())

    conns: list[dict] = []
    for block in blocks:
        parts = block.split(None, 5)
        if len(parts) < 5:
            continue
        state, _recv_q, _send_q, local, remote = parts[:5]
        rest = parts[5] if len(parts) > 5 else ""
        owners = _USERS_RE.findall(rest)
        sent = _SENT_RE.search(rest)
        recv = _RECV_RE.search(rest)
        lip, lport = _split_addr(local)
        rip, rport = _split_addr(remote)
        conns.append({
            "state": state,
            "lip": lip, "lport": lport,
            "rip": rip, "rport": rport,
            "pid": int(owners[0][1]) if owners else None,
            "comm": owners[0][0] if owners else None,
            "sent": int(sent.group(1)) if sent else 0,
            "recv": int(recv.group(1)) if recv else 0,
        })
    return conns


class Resolver:
    """DNS reverso em segundo plano; devolve o que já está em cache."""

    def __init__(self) -> None:
        self._cache: dict[str, str | None] = {}
        self._pending: set[str] = set()
        self._lock = threading.Lock()
        self._pool = ThreadPoolExecutor(max_workers=4, thread_name_prefix="rdns")

    def _work(self, ip: str) -> None:
        try:
            name = socket.gethostbyaddr(ip)[0]
        except (OSError, UnicodeError):
            name = None
        with self._lock:
            self._cache[ip] = name
            self._pending.discard(ip)

    def lookup(self, ip: str) -> str | None:
        with self._lock:
            if ip in self._cache:
                return self._cache[ip]
            if ip not in self._pending and len(self._pending) < 40:
                self._pending.add(ip)
                self._pool.submit(self._work, ip)
        return None


class NetworkProcessMonitor:
    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._prev: dict[tuple, tuple[int, int, float]] = {}
        self._resolver = Resolver()
        self.available = shutil.which("ss") is not None

    def _read_ss(self) -> list[dict] | None:
        try:
            out = subprocess.run(
                ["ss", "-H", "-t", "-i", "-n", "-p", "state", "established"],
                capture_output=True, text=True, timeout=5,
            )
        except (OSError, subprocess.SubprocessError):
            return None
        return parse_ss(out.stdout) if out.returncode == 0 else None

    def _fallback(self) -> list[dict]:
        conns = []
        try:
            raw = psutil.net_connections(kind="tcp")
        except (psutil.AccessDenied, OSError):
            return []
        for c in raw:
            if c.status != psutil.CONN_ESTABLISHED or not c.raddr:
                continue
            conns.append({
                "state": "ESTAB", "lip": c.laddr.ip, "lport": c.laddr.port,
                "rip": c.raddr.ip, "rport": c.raddr.port,
                "pid": c.pid, "comm": None, "sent": None, "recv": None,
            })
        return conns

    def snapshot(self, include_local: bool = False, resolve: bool = True) -> dict:
        with self._lock:
            now = time.monotonic()
            conns = self._read_ss() if self.available else None
            rates_available = conns is not None
            if conns is None:
                conns = self._fallback()

            current: dict[tuple, tuple[int, int, float]] = {}
            per_pid: dict[int | None, dict] = {}
            for c in conns:
                if not include_local and is_local(c["rip"]):
                    continue
                key = (c["lip"], c["lport"], c["rip"], c["rport"], c["pid"])
                up = down = 0.0
                if rates_available:
                    current[key] = (c["sent"], c["recv"], now)
                    old = self._prev.get(key)
                    if old:
                        span = max(now - old[2], 0.001)
                        up = max(0.0, (c["sent"] - old[0]) / span)
                        down = max(0.0, (c["recv"] - old[1]) / span)
                entry = per_pid.setdefault(c["pid"], {
                    "pid": c["pid"], "name": c["comm"], "up": 0.0, "down": 0.0, "dests": {},
                })
                entry["up"] += up
                entry["down"] += down
                if not entry["name"]:
                    entry["name"] = c["comm"]
                dest_key = (c["rip"], c["rport"])
                dest = entry["dests"].setdefault(dest_key, {
                    "ip": c["rip"], "port": c["rport"], "up": 0.0, "down": 0.0, "conns": 0,
                    "local": is_local(c["rip"]),
                })
                dest["up"] += up
                dest["down"] += down
                dest["conns"] += 1
            if rates_available:
                self._prev = current

            rows = []
            for pid, entry in per_pid.items():
                name = entry["name"]
                if pid is not None and not name:
                    try:
                        name = psutil.Process(pid).name()
                    except psutil.Error:
                        name = None
                dests = sorted(entry["dests"].values(), key=lambda d: (d["up"] + d["down"], d["conns"]), reverse=True)
                for d in dests:
                    d["host"] = self._resolver.lookup(d["ip"]) if resolve and not d["local"] else None
                    d["up"], d["down"] = round(d["up"]), round(d["down"])
                rows.append({
                    "pid": pid,
                    "name": name or ("(sem acesso)" if pid is None else "?"),
                    "up": round(entry["up"]),
                    "down": round(entry["down"]),
                    "conns": sum(d["conns"] for d in dests),
                    "dests": dests[:12],
                    "dest_count": len(dests),
                })
            rows.sort(key=lambda r: (r["up"] + r["down"], r["conns"]), reverse=True)
            return {"rows": rows[:60], "rates": rates_available}
