"""Métricas em tempo real: CPU, RAM, rede, consumo em watts e I/O de disco."""
from __future__ import annotations

import os
import platform
import re
import shutil
import socket
import subprocess
import threading
import time
from collections import deque
from pathlib import Path
from typing import Callable

import psutil

SYS_NET = Path("/sys/class/net")
DISK_IO_RE = re.compile(r"^(sd[a-z]+|vd[a-z]+|xvd[a-z]+|hd[a-z]+|nvme\d+n\d+|md\d+)$")
HISTORY_LEN = 300


# --------------------------------------------------------------------------
# Informações estáticas do sistema
# --------------------------------------------------------------------------
def _os_release() -> dict[str, str]:
    data: dict[str, str] = {}
    for candidate in ("/etc/os-release", "/usr/lib/os-release"):
        try:
            for line in Path(candidate).read_text().splitlines():
                if "=" in line and not line.startswith("#"):
                    key, _, value = line.partition("=")
                    data[key] = value.strip().strip('"')
            break
        except OSError:
            continue
    return data


def _cpu_model() -> str:
    try:
        for line in Path("/proc/cpuinfo").read_text().splitlines():
            if line.lower().startswith(("model name", "hardware", "cpu model")):
                return line.split(":", 1)[1].strip()
    except OSError:
        pass
    return platform.processor() or platform.machine()


def system_info() -> dict:
    osr = _os_release()
    debian_version = None
    try:
        debian_version = Path("/etc/debian_version").read_text().strip()
    except OSError:
        pass
    return {
        "hostname": socket.gethostname(),
        "os_name": osr.get("NAME", platform.system()),
        "os_pretty": osr.get("PRETTY_NAME", platform.platform()),
        "os_version": osr.get("VERSION_ID", ""),
        "os_codename": osr.get("VERSION_CODENAME", ""),
        "debian_version": debian_version,
        "kernel": platform.release(),
        "arch": platform.machine(),
        "cpu_model": _cpu_model(),
        "cpu_cores": psutil.cpu_count(logical=False) or psutil.cpu_count() or 1,
        "cpu_threads": psutil.cpu_count() or 1,
        "ram_total": psutil.virtual_memory().total,
        "boot_time": psutil.boot_time(),
    }


# --------------------------------------------------------------------------
# Consumo em watts (do sensor mais confiável para o menos confiável)
# --------------------------------------------------------------------------
class PowerReader:
    """IPMI (máquina inteira) > RAPL > hwmon > bateria > estimativa pela carga da CPU."""

    def __init__(self, settings: Callable[[], dict]) -> None:
        self._settings = settings
        self._rapl: tuple[str, list[Path], dict[Path, int]] | None = None
        self._rapl_scanned = False
        self._rapl_last: tuple[dict[Path, int], float] | None = None
        self._ipmi_value: float | None = None
        self._ipmi_started = False

    # RAPL -----------------------------------------------------------------
    def _scan_rapl(self) -> None:
        self._rapl_scanned = True
        base = Path("/sys/class/powercap")
        if not base.is_dir():
            return
        zones = [p for p in sorted(base.glob("intel-rapl:*")) if p.name.count(":") == 1]
        named: dict[str, Path] = {}
        for zone in zones:
            try:
                named[(zone / "name").read_text().strip()] = zone
            except OSError:
                continue
        if "psys" in named:
            chosen, label = [named["psys"]], "RAPL (plataforma)"
        else:
            chosen = [p for n, p in named.items() if n.startswith("package")]
            label = "RAPL (CPU e RAM)"
        if not chosen:
            return
        ranges: dict[Path, int] = {}
        for zone in chosen:
            try:
                ranges[zone] = int((zone / "max_energy_range_uj").read_text())
            except (OSError, ValueError):
                ranges[zone] = 2**32
        self._rapl = (label, chosen, ranges)

    def _read_rapl(self) -> tuple[float, str] | None:
        if not self._rapl_scanned:
            self._scan_rapl()
        if not self._rapl:
            return None
        label, zones, ranges = self._rapl
        now = time.monotonic()
        energy: dict[Path, int] = {}
        for zone in zones:
            try:
                energy[zone] = int((zone / "energy_uj").read_text())
            except (OSError, ValueError):
                return None
        previous = self._rapl_last
        self._rapl_last = (energy, now)
        if previous is None:
            return None
        last_energy, last_time = previous
        elapsed = now - last_time
        if elapsed < 0.2:
            return None
        delta = 0
        for zone, value in energy.items():
            diff = value - last_energy.get(zone, value)
            if diff < 0:
                diff += ranges[zone]
            delta += diff
        return delta / 1_000_000 / elapsed, label

    # IPMI -----------------------------------------------------------------
    def _ipmi_loop(self) -> None:
        pattern = re.compile(r"Instantaneous power reading:\s+(\d+)\s+Watts")
        while True:
            try:
                out = subprocess.run(
                    ["ipmitool", "dcmi", "power", "reading"],
                    capture_output=True, text=True, timeout=5,
                ).stdout
                match = pattern.search(out)
                self._ipmi_value = float(match.group(1)) if match else None
            except (OSError, subprocess.SubprocessError):
                self._ipmi_value = None
            time.sleep(5)

    def _read_ipmi(self) -> tuple[float, str] | None:
        if not self._ipmi_started:
            self._ipmi_started = True
            if shutil.which("ipmitool") and Path("/dev/ipmi0").exists():
                threading.Thread(target=self._ipmi_loop, daemon=True).start()
        if self._ipmi_value is None:
            return None
        return self._ipmi_value, "IPMI (máquina inteira)"

    # hwmon e bateria --------------------------------------------------------
    @staticmethod
    def _read_hwmon() -> tuple[float, str] | None:
        total, found = 0.0, False
        for hw in Path("/sys/class/hwmon").glob("hwmon*"):
            for name in ("power1_average", "power1_input"):
                try:
                    total += int((hw / name).read_text()) / 1_000_000
                    found = True
                    break
                except (OSError, ValueError):
                    continue
        return (total, "Sensor hwmon") if found else None

    @staticmethod
    def _read_battery() -> tuple[float, str] | None:
        for bat in Path("/sys/class/power_supply").glob("BAT*"):
            try:
                if (bat / "status").read_text().strip() != "Discharging":
                    continue
                return int((bat / "power_now").read_text()) / 1_000_000, "Bateria"
            except (OSError, ValueError):
                continue
        return None

    # API ------------------------------------------------------------------
    def read(self, cpu_percent: float) -> dict:
        for reader in (self._read_ipmi, self._read_rapl, self._read_hwmon, self._read_battery):
            try:
                result = reader()
            except Exception:  # noqa: BLE001 - sensor com defeito não derruba a coleta
                result = None
            if result is not None:
                watts, label = result
                return {"w": round(watts, 1), "label": label, "estimated": False}
        cfg = self._settings()
        idle, peak = cfg["power_idle_w"], cfg["power_max_w"]
        watts = idle + (peak - idle) * max(0.0, min(cpu_percent, 100.0)) / 100
        return {"w": round(watts, 1), "label": "Estimado pela carga da CPU", "estimated": True}


# --------------------------------------------------------------------------
# Amostrador
# --------------------------------------------------------------------------
def _cpu_temperature() -> float | None:
    try:
        sensors = psutil.sensors_temperatures()
    except (AttributeError, OSError):
        return None
    for key in ("coretemp", "k10temp", "zenpower", "cpu_thermal", "acpitz"):
        readings = [t.current for t in sensors.get(key, []) if t.current]
        if readings:
            return round(max(readings), 1)
    return None


def _is_physical_nic(name: str) -> bool:
    return name != "lo" and (SYS_NET / name / "device").exists()


class Sampler(threading.Thread):
    """Coleta uma amostra por segundo e mantém um histórico curto na memória."""

    def __init__(self, settings: Callable[[], dict], interval: float = 1.0) -> None:
        super().__init__(daemon=True, name="sampler")
        self.interval = interval
        self.power = PowerReader(settings)
        self._stop_event = threading.Event()
        self._lock = threading.Lock()
        self._history: deque[dict] = deque(maxlen=HISTORY_LEN)
        self._latest: dict | None = None
        self._last_net: tuple[int, int, float] | None = None
        self._last_dio: tuple[dict, float] | None = None
        self._nics: list[str] = []
        self._nics_at = 0.0

    def stop(self) -> None:
        self._stop_event.set()

    @property
    def latest(self) -> dict | None:
        with self._lock:
            return self._latest

    def history(self) -> list[dict]:
        with self._lock:
            return list(self._history)

    def _nic_names(self, counters: dict) -> list[str]:
        if time.monotonic() - self._nics_at > 30 or not self._nics:
            physical = [n for n in counters if _is_physical_nic(n)]
            self._nics = physical or [n for n in counters if n != "lo"]
            self._nics_at = time.monotonic()
        return [n for n in self._nics if n in counters]

    def _sample(self) -> dict:
        now = time.time()
        mono = time.monotonic()
        cores = psutil.cpu_percent(interval=None, percpu=True)
        cpu = sum(cores) / len(cores) if cores else 0.0
        vm = psutil.virtual_memory()
        swap = psutil.swap_memory()

        counters = psutil.net_io_counters(pernic=True)
        names = self._nic_names(counters)
        sent = sum(counters[n].bytes_sent for n in names)
        recv = sum(counters[n].bytes_recv for n in names)
        up = down = 0.0
        if self._last_net:
            l_sent, l_recv, l_time = self._last_net
            span = max(mono - l_time, 0.001)
            up = max(0.0, (sent - l_sent) / span)
            down = max(0.0, (recv - l_recv) / span)
        self._last_net = (sent, recv, mono)

        dio: dict[str, list[float]] = {}
        try:
            current = {k: v for k, v in psutil.disk_io_counters(perdisk=True).items() if DISK_IO_RE.match(k)}
        except (OSError, AttributeError):
            current = {}
        if self._last_dio:
            old, old_time = self._last_dio
            span = max(mono - old_time, 0.001)
            for name, now_io in current.items():
                if name in old:
                    dio[name] = [
                        max(0.0, (now_io.read_bytes - old[name].read_bytes) / span),
                        max(0.0, (now_io.write_bytes - old[name].write_bytes) / span),
                    ]
        self._last_dio = (current, mono)

        try:
            load = list(os.getloadavg())
        except OSError:
            load = [0.0, 0.0, 0.0]

        return {
            "ts": now,
            "cpu": round(cpu, 1),
            "cores": [round(c, 1) for c in cores],
            "temp": _cpu_temperature(),
            "load": [round(x, 2) for x in load],
            "ram": {
                "used": vm.total - vm.available,
                "total": vm.total,
                "pct": round(vm.percent, 1),
            },
            "swap": {"used": swap.used, "total": swap.total, "pct": round(swap.percent, 1)},
            "net": {"up": round(up), "down": round(down), "nics": names},
            "power": self.power.read(cpu),
            "dio": {k: [round(v[0]), round(v[1])] for k, v in dio.items()},
        }

    def run(self) -> None:
        psutil.cpu_percent(interval=None, percpu=True)  # primeira leitura serve só de base
        next_tick = time.monotonic()
        while not self._stop_event.is_set():
            try:
                sample = self._sample()
            except Exception:  # noqa: BLE001 - uma falha não pode matar o amostrador
                sample = None
            if sample:
                compact = {
                    "t": sample["ts"],
                    "cpu": sample["cpu"],
                    "ram": sample["ram"]["pct"],
                    "up": sample["net"]["up"],
                    "down": sample["net"]["down"],
                    "w": sample["power"]["w"],
                }
                with self._lock:
                    self._latest = sample
                    self._history.append(compact)
            next_tick += self.interval
            delay = next_tick - time.monotonic()
            if delay < 0:
                next_tick = time.monotonic()
                delay = 0
            self._stop_event.wait(delay)
