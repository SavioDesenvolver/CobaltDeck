"""Coletor e controlador IPMI: energia, tensões, temperaturas, ventoinhas e PWM.

Lê sensores via `ipmitool` (local `/dev/ipmi*`), mantém histórico temporal para
gráficos em tempo real e oferece controle manual/automático de ventoinhas com
suporte a perfis Dell iDRAC, Supermicro, Intel BMC, ASRock Rack e hwmon PWM.
Suporta `PANEL_MOCK_IPMI=<arquivo.json>` para desenvolvimento e testes sem BMC.
"""
from __future__ import annotations

import json
import logging
import os
import re
import shutil
import subprocess
import threading
import time
from collections import deque
from pathlib import Path

from ..config import DATA_DIR

log = logging.getLogger("painel.ipmi")

HISTORY_LEN = 300
FAN_PROFILES = ("auto", "dell", "supermicro", "intel", "asrock", "hwmon")


def _run(cmd: list[str], timeout: float = 6.0) -> tuple[int, str, str]:
    env = {**os.environ, "LC_ALL": "C", "LANG": "C"}
    try:
        res = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout, env=env)
        return res.returncode, res.stdout, res.stderr
    except (OSError, subprocess.SubprocessError) as exc:
        return 1, "", str(exc)


def _to_float(val: str) -> float | None:
    s = (val or "").strip().replace(",", ".")
    if not s or s.lower() in ("na", "n/a", "none", "---"):
        return None
    try:
        return float(s)
    except ValueError:
        return None


# --------------------------------------------------------------------------
# Parsers puros
# --------------------------------------------------------------------------
def parse_mc_info(text: str | None) -> dict:
    """Interpreta saída de `ipmitool mc info`."""
    info: dict[str, str | None] = {
        "manufacturer": None,
        "product": None,
        "firmware": None,
        "ipmi_version": None,
        "device_id": None,
    }
    for line in (text or "").splitlines():
        if ":" not in line:
            continue
        k, _, v = line.partition(":")
        key = k.strip().lower()
        val = v.strip()
        if key == "manufacturer name":
            info["manufacturer"] = val
        elif key == "product name":
            info["product"] = val
        elif key == "firmware revision":
            info["firmware"] = val
        elif key == "ipmi version":
            info["ipmi_version"] = val
        elif key == "device id":
            info["device_id"] = val
    return info


def parse_dcmi_power(text: str | None) -> dict | None:
    """Interpreta saída de `ipmitool dcmi power reading`."""
    raw = text or ""
    if not raw.strip():
        return None
    out: dict[str, float | str | None] = {
        "instant_w": None,
        "min_w": None,
        "max_w": None,
        "avg_w": None,
        "state": None,
    }
    patterns = (
        ("instant_w", r"Instantaneous power reading:\s*([\d.]+)\s*W"),
        ("min_w", r"Minimum during sampling period:\s*([\d.]+)\s*W"),
        ("max_w", r"Maximum during sampling period:\s*([\d.]+)\s*W"),
        ("avg_w", r"Average power reading over sample period:\s*([\d.]+)\s*W"),
    )
    for field, pat in patterns:
        if m := re.search(pat, raw, re.I):
            out[field] = float(m.group(1))
    if m := re.search(r"Power measurement:\s*(\S+)", raw, re.I):
        out["state"] = m.group(1)
    if all(out[k] is None for k in ("instant_w", "min_w", "max_w", "avg_w")):
        return None
    return out


def _categorize_sensor(name: str, unit: str) -> str:
    u = unit.lower()
    n = name.lower()
    if "watt" in u or u == "w" or "power" in n or "pwr" in n:
        return "power"
    if "amp" in u or u == "a" or "curr" in n:
        return "current"
    if "volt" in u or u == "v":
        return "voltage"
    if "rpm" in u or "fan" in n:
        return "fan"
    if "degree" in u or u in ("c", "°c", "f") or "temp" in n:
        return "temp"
    return "other"


def _normalize_status(raw_status: str) -> str:
    s = (raw_status or "").strip().lower()
    if not s or s == "na":
        return "na"
    if s == "ok":
        return "ok"
    if any(k in s for k in ("nr", "cr", "lcr", "ucr", "fail", "assert")):
        return "critical"
    if any(k in s for k in ("nc", "lnc", "unc", "warn")):
        return "warn"
    return "info"


def parse_ipmi_sensors(text: str | None) -> list[dict]:
    """Interpreta saída de `ipmitool sensor` (colunas separadas por '|')."""
    sensors: list[dict] = []
    for line in (text or "").splitlines():
        if "|" not in line:
            continue
        cols = [c.strip() for c in line.split("|")]
        if len(cols) < 4:
            continue
        name, val_str, unit, status_str = cols[0], cols[1], cols[2], cols[3]
        if not name:
            continue
        val = _to_float(val_str)
        category = _categorize_sensor(name, unit)
        status = _normalize_status(status_str)
        # Colunas extras: LNR(4), LCR(5), LNC(6), UNC(7), UCR(8), UNR(9)
        lcr = _to_float(cols[5]) if len(cols) > 5 else None
        lnc = _to_float(cols[6]) if len(cols) > 6 else None
        unc = _to_float(cols[7]) if len(cols) > 7 else None
        ucr = _to_float(cols[8]) if len(cols) > 8 else None
        sensors.append({
            "name": name,
            "category": category,
            "value": val,
            "raw_value": val_str,
            "unit": "" if unit.lower() in ("na", "discrete", "unspecified") else unit,
            "status": status,
            "raw_status": status_str,
            "lcr": lcr,
            "lnc": lnc,
            "unc": unc,
            "ucr": ucr,
        })
    return sensors


PSU_NAME_RE = re.compile(r"\b(PS\d+|PSU\s?\d+|PWR\s?\d+|POWER\s?\d+)\b", re.I)


def group_psu_sensors(sensors: list[dict]) -> list[dict]:
    """Agrupa sensores de tensão/corrente/potência por fonte (PS1, PS2, PSU1…).

    Sensores cujo nome cita uma fonte entram no grupo dela; os demais ficam
    fora (tensões de trilho da placa, etc.). Usado pela aba Energia.
    """
    groups: dict[str, list[dict]] = {}
    for sensor in sensors:
        if sensor.get("category") not in ("voltage", "current", "power"):
            continue
        match = PSU_NAME_RE.search(sensor.get("name") or "")
        if not match:
            continue
        key = re.sub(r"\s+", "", match.group(1)).upper()
        groups.setdefault(key, []).append(sensor)
    out = []
    for key in sorted(groups, key=lambda g: (len(g), g)):
        members = sorted(groups[key], key=lambda s: s.get("name") or "")
        volts = [s["value"] for s in members if s["category"] == "voltage" and s["value"] is not None]
        amps = [s["value"] for s in members if s["category"] == "current" and s["value"] is not None]
        watts = [s["value"] for s in members if s["category"] == "power" and s["value"] is not None]
        status = "ok"
        for s in members:
            if s.get("status") == "critical":
                status = "critical"
                break
            if s.get("status") == "warn":
                status = "warn"
        out.append({
            "id": key,
            "status": status,
            "voltage_v": volts[0] if len(volts) == 1 else (volts or None),
            "current_a": amps[0] if len(amps) == 1 else (amps or None),
            "power_w": watts[0] if len(watts) == 1 else (watts or None),
            "sensors": members,
        })
    return out


def detect_vendor_profile(manufacturer: str | None, board: str | None = None) -> str:
    hay = f"{manufacturer or ''} {board or ''}".lower()
    if "dell" in hay:
        return "dell"
    if "supermicro" in hay:
        return "supermicro"
    if "asrock" in hay:
        return "asrock"
    if "intel" in hay:
        return "intel"
    # Não envia comandos raw de outro fabricante por adivinhação: alguns BMCs
    # interpretam esses bytes como operações não relacionadas às ventoinhas.
    return "hwmon" if _hwmon_pwm_paths() else "unknown"


def _read_dmi_board() -> str:
    parts = []
    for fname in ("sys_vendor", "product_name", "board_vendor", "board_name"):
        p = Path("/sys/class/dmi/id") / fname
        try:
            parts.append(p.read_text(encoding="utf-8", errors="replace").strip())
        except OSError:
            continue
    return " ".join(filter(None, parts))


def _hwmon_pwm_paths() -> list[Path]:
    base = Path("/sys/class/hwmon")
    if not base.is_dir():
        return []
    found: list[Path] = []
    for hw in sorted(base.glob("hwmon*")):
        for pwm in sorted(hw.glob("pwm[0-9]*")):
            if pwm.name.isdigit() or re.match(r"^pwm\d+$", pwm.name):
                found.append(pwm)
    return found


def _has_ipmi_device() -> bool:
    return any(Path("/dev").glob("ipmi*"))


# --------------------------------------------------------------------------
# Controle de ventoinhas (IPMI raw / hwmon PWM)
# --------------------------------------------------------------------------
def _run_raw_sequence(commands: list[list[str]]) -> None:
    for args in commands:
        rc, _, err = _run(["ipmitool", "raw", *args], timeout=6.0)
        if rc != 0:
            msg = err.strip() or "Falha ao enviar comando IPMI raw."
            if any(x in msg.lower() for x in ("invalid command", "0xc1", "not supported", "illegal")):
                raise RuntimeError(
                    f"A BMC recusou o comando manual ({msg}). Algumas placas (ex.: Intel S1200) "
                    "bloqueiam o controle manual de ventoinhas via IPMI e aceitam ajustes apenas no perfil de cooling da BIOS."
                )
            raise RuntimeError(msg)


def _apply_hwmon_pwm(manual: bool, pct: int = 50) -> None:
    pwms = _hwmon_pwm_paths()
    if not pwms:
        raise RuntimeError("Nenhuma interface PWM encontrada em /sys/class/hwmon.")
    val = round(max(0, min(100, pct)) * 255 / 100)
    wrote = 0
    for pwm in pwms:
        en = pwm.with_name(f"{pwm.name}_enable")
        try:
            if en.exists():
                en.write_text("1" if manual else "2", encoding="utf-8")
            if manual:
                pwm.write_text(str(val), encoding="utf-8")
            wrote += 1
        except OSError:
            continue
    if wrote == 0:
        raise RuntimeError("Sem permissão ou suporte para gravar nos controles PWM do kernel.")


def apply_fan_command(profile: str, *, manual: bool, pct: int = 50) -> None:
    pct = max(10, min(100, int(pct)))
    hx = f"0x{pct:02x}"

    if profile == "hwmon":
        _apply_hwmon_pwm(manual=manual, pct=pct)
        return

    if not shutil.which("ipmitool") or not _has_ipmi_device():
        raise RuntimeError("ipmitool ou /dev/ipmi0 não disponível neste servidor.")

    if profile == "dell":
        cmds = (
            [["0x30", "0x30", "0x01", "0x00"], ["0x30", "0x30", "0x02", "0xff", hx]]
            if manual
            else [["0x30", "0x30", "0x01", "0x01"]]
        )
        _run_raw_sequence(cmds)
        return

    if profile == "supermicro":
        cmds = (
            [
                ["0x30", "0x45", "0x01", "0x01"],
                ["0x30", "0x70", "0x66", "0x01", "0x00", hx],
                ["0x30", "0x70", "0x66", "0x01", "0x01", hx],
            ]
            if manual
            else [["0x30", "0x45", "0x01", "0x02"]]
        )
        _run_raw_sequence(cmds)
        return

    if profile == "intel":
        cmds = (
            [["0x30", "0x8c", hx]]
            if manual
            else [["0x30", "0x89", "0xff", "0x44", "0x10", "0x01", "0x01", "0x01", "0x03"]]
        )
        _run_raw_sequence(cmds)
        return

    if profile == "asrock":
        if manual:
            _run_raw_sequence([["0x3a", "0xd8", *(["0x01"] * 16)], ["0x3a", "0xd6", *([hx] * 16)]])
        else:
            _run_raw_sequence([["0x3a", "0xd8", *(["0x00"] * 16)]])
        return

    raise ValueError(f"Perfil de ventoinha inválido: {profile}")


# --------------------------------------------------------------------------
# Serviço com histórico e estado de ventoinha
# --------------------------------------------------------------------------
class IpmiService:
    def __init__(self, state_path: Path | None = None, ttl: float = 2.0) -> None:
        self._state_path = state_path or (DATA_DIR / "ipmi_fan.json")
        self._ttl = ttl
        self._lock = threading.Lock()
        self._history: deque[dict] = deque(maxlen=HISTORY_LEN)
        self._cache: dict | None = None
        self._cache_fixture: str | None = None
        self._stamp = 0.0
        self._bmc_cache: dict | None = None
        self._sampler_started = False
        self._stop = threading.Event()
        self._fan_state = self._load_fan_state()

    def _load_fan_state(self) -> dict:
        default = {"mode": "auto", "target_pct": 50, "profile": "auto", "detected_profile": "unknown", "last_error": None}
        try:
            raw = json.loads(self._state_path.read_text(encoding="utf-8"))
            if isinstance(raw, dict):
                default.update({k: raw[k] for k in default if k in raw})
        except (OSError, ValueError):
            pass
        return default

    def _save_fan_state(self) -> None:
        self._state_path.parent.mkdir(parents=True, exist_ok=True)
        tmp = self._state_path.with_suffix(".tmp")
        try:
            tmp.write_text(json.dumps(self._fan_state, indent=2), encoding="utf-8")
            os.replace(tmp, self._state_path)
        except OSError as exc:
            log.warning("Não foi possível salvar estado das ventoinhas IPMI: %s", exc)

    def start_sampler(self) -> None:
        with self._lock:
            if self._sampler_started:
                return
            if not (os.environ.get("PANEL_MOCK_IPMI") or (shutil.which("ipmitool") and _has_ipmi_device())):
                return
            self._sampler_started = True
        threading.Thread(target=self._loop, daemon=True, name="ipmi").start()

    def _loop(self) -> None:
        while not self._stop.is_set():
            self._stop.wait(2.5)
            if self._stop.is_set():
                break
            try:
                self.snapshot(force=True)
            except Exception:  # noqa: BLE001
                pass

    def _collect_once(self) -> dict:
        fixture = os.environ.get("PANEL_MOCK_IPMI")
        if fixture:
            data = json.loads(Path(fixture).read_text(encoding="utf-8"))
            sensors = data.get("sensors", [])
            bmc = data.get("bmc", {"manufacturer": "Mock BMC", "product": "Server", "firmware": "1.0"})
            dcmi = data.get("dcmi")
            available = bool(data.get("available", True))
            reason = data.get("reason")
            mock = True
        else:
            has_tool = shutil.which("ipmitool") is not None
            has_dev = _has_ipmi_device()
            mock = False
            if not has_tool or not has_dev:
                available = False
                reason = (
                    "Comando 'ipmitool' não encontrado no servidor."
                    if not has_tool
                    else "Dispositivo /dev/ipmi0 não encontrado (carregue ipmi_devintf e ipmi_si ou verifique se o servidor possui BMC)."
                )
                return {
                    "available": False,
                    "mock": False,
                    "reason": reason,
                    "has_tool": has_tool,
                    "has_device": has_dev,
                    "bmc": {},
                    "dcmi": None,
                    "sensors": [],
                    "power_w": None,
                    "fan_avg_rpm": None,
                    "temp_max_c": None,
                    "fans": [],
                    "voltages": [],
                    "temps": [],
                    "powers": [],
                    "others": [],
                    "fan_control": dict(self._fan_state),
                    "psu": [],
                    "history": [],
                    "ts": time.time(),
                }
            available = True
            reason = None
            if self._bmc_cache is None:
                rc, mc_out, _ = _run(["ipmitool", "mc", "info"], timeout=5.0)
                self._bmc_cache = parse_mc_info(mc_out) if rc == 0 else {}
            bmc = dict(self._bmc_cache)

            rc_s, s_out, s_err = _run(["ipmitool", "sensor"], timeout=8.0)
            sensors = parse_ipmi_sensors(s_out) if rc_s == 0 else []
            if rc_s != 0 and not sensors:
                reason = s_err.strip() or "Falha ao ler sensores IPMI."
            rc_d, d_out, _ = _run(["ipmitool", "dcmi", "power", "reading"], timeout=5.0)
            dcmi = parse_dcmi_power(d_out) if rc_d == 0 else None

        powers = [s for s in sensors if s["category"] in ("power", "current")]
        voltages = [s for s in sensors if s["category"] == "voltage"]
        fans = [s for s in sensors if s["category"] == "fan"]
        temps = [s for s in sensors if s["category"] == "temp"]
        others = [s for s in sensors if s["category"] == "other"]

        power_w = dcmi["instant_w"] if dcmi and dcmi.get("instant_w") is not None else None
        if power_w is None:
            watt_sensors = [
                s["value"] for s in sensors
                if s["category"] == "power"
                and s["value"] is not None
                and ("watt" in (s["unit"] or "").lower() or (s["unit"] or "").strip().lower() == "w")
            ]
            if watt_sensors:
                power_w = round(sum(watt_sensors), 1)

        detected = detect_vendor_profile(bmc.get("manufacturer"), _read_dmi_board())
        with self._lock:
            self._fan_state["detected_profile"] = detected
            fan_ctl = dict(self._fan_state)

        fan_rpms = [f["value"] for f in fans if f["value"] is not None]
        fan_avg = round(sum(fan_rpms) / len(fan_rpms)) if fan_rpms else None
        # Sensores de margem térmica (ex.: P1 Therm Margin = -55 °C) são negativos em relação a TjMax
        real_temps = [
            t["value"] for t in temps
            if t["value"] is not None and not re.search(r"(margin|mrgn)", t["name"], re.I)
        ]
        temp_vals = real_temps or [t["value"] for t in temps if t["value"] is not None]
        temp_max = round(max(temp_vals), 1) if temp_vals else None
        temp_avg = round(sum(temp_vals) / len(temp_vals), 1) if temp_vals else None

        now = time.time()
        point = {
            "t": now,
            "w": power_w,
            "fan_avg": fan_avg,
            "fans": [f["value"] for f in fans[:6]],
            "temp_max": temp_max,
            "temp_avg": temp_avg,
        }
        with self._lock:
            self._history.append(point)
            history = list(self._history)

        return {
            "available": available,
            "mock": mock,
            "reason": reason,
            "has_tool": True,
            "has_device": True,
            "bmc": bmc,
            "dcmi": dcmi,
            "power_w": power_w,
            "fan_avg_rpm": fan_avg,
            "temp_max_c": temp_max,
            "fans": fans,
            "voltages": voltages,
            "temps": temps,
            "powers": powers,
            "others": others,
            "sensors": sensors,
            "psu": group_psu_sensors(sensors),
            "fan_control": fan_ctl,
            "history": history,
            "ts": now,
        }

    def snapshot(self, force: bool = False) -> dict:
        fixture = os.environ.get("PANEL_MOCK_IPMI")
        self.start_sampler()
        with self._lock:
            if (
                not force
                and self._cache
                and self._cache_fixture == fixture
                and (time.monotonic() - self._stamp) < self._ttl
            ):
                return dict(self._cache)
        snap = self._collect_once()
        with self._lock:
            self._cache = snap
            self._cache_fixture = fixture
            self._stamp = time.monotonic()
        return dict(snap)

    def set_fan(self, *, mode: str, target_pct: int | None = None, profile: str | None = None) -> dict:
        if mode not in ("auto", "manual"):
            raise ValueError("Modo inválido: use 'auto' ou 'manual'.")
        with self._lock:
            cur_profile = profile or self._fan_state.get("profile") or "auto"
            if cur_profile not in FAN_PROFILES:
                raise ValueError("Perfil de ventoinha inválido.")
            resolved_profile = self._fan_state.get("detected_profile", "unknown") if cur_profile == "auto" else cur_profile
            pct = self._fan_state.get("target_pct", 50) if target_pct is None else int(target_pct)
        pct = max(10, min(100, pct))
        if resolved_profile == "unknown":
            raise RuntimeError(
                "Fabricante da BMC não reconhecido. Selecione explicitamente o perfil correto "
                "antes de controlar as ventoinhas; comandos raw variam por placa."
            )

        is_mock = bool(os.environ.get("PANEL_MOCK_IPMI"))
        if not is_mock:
            apply_fan_command(resolved_profile, manual=(mode == "manual"), pct=pct)

        with self._lock:
            self._fan_state.update({
                "mode": mode,
                "target_pct": pct,
                "profile": cur_profile,
                "last_error": None,
            })
            self._save_fan_state()
            self._stamp = 0.0
            return dict(self._fan_state)
