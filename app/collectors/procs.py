"""Lista de processos com uso de CPU e memória."""
from __future__ import annotations

import pwd
import threading
import time

import psutil


class ProcessTable:
    """Mantém os objetos Process entre chamadas para que cpu_percent funcione."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._procs: dict[int, psutil.Process] = {}
        self._users: dict[int, str] = {}
        self._ncpu = psutil.cpu_count() or 1

    def _user(self, uid: int) -> str:
        if uid not in self._users:
            try:
                self._users[uid] = pwd.getpwuid(uid).pw_name
            except KeyError:
                self._users[uid] = str(uid)
        return self._users[uid]

    def snapshot(self) -> list[dict]:
        with self._lock:
            alive = set(psutil.pids())
            first_run = not self._procs
            for pid in list(self._procs):
                if pid not in alive:
                    del self._procs[pid]
            for pid in alive:
                if pid not in self._procs:
                    try:
                        proc = psutil.Process(pid)
                        proc.cpu_percent(None)
                        self._procs[pid] = proc
                    except (psutil.NoSuchProcess, psutil.AccessDenied):
                        continue
            if first_run:
                time.sleep(0.4)

            rows: list[dict] = []
            for pid, proc in list(self._procs.items()):
                try:
                    with proc.oneshot():
                        name = proc.name()
                        cmd = " ".join(proc.cmdline())[:240] or f"[{name}]"
                        raw_cpu = proc.cpu_percent(None)
                        mem = proc.memory_info()
                        mem_pct = proc.memory_percent()
                        rows.append({
                            "pid": pid,
                            "name": name,
                            "cmd": cmd,
                            "user": self._user(proc.uids().real),
                            "cpu": round(min(raw_cpu / self._ncpu, 100.0), 1),
                            "cpu_core": round(raw_cpu, 1),
                            "rss": mem.rss,
                            "vms": mem.vms,
                            "mem_pct": round(mem_pct, 1),
                            "threads": proc.num_threads(),
                            "status": proc.status(),
                        })
                except (psutil.NoSuchProcess, psutil.AccessDenied, psutil.ZombieProcess):
                    self._procs.pop(pid, None)
            return rows

    def top(self, sort: str, limit: int) -> list[dict]:
        key = {"cpu": "cpu", "mem": "rss"}.get(sort, "cpu")
        rows = self.snapshot()
        rows.sort(key=lambda r: (r[key], r["rss"]), reverse=True)
        return rows[:limit]
