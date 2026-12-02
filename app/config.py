"""Diretório de dados e configurações persistentes do painel."""
from __future__ import annotations

import json
import logging
import os
import re
import threading
from pathlib import Path

log = logging.getLogger("painel.config")


def _data_dir() -> Path:
    wanted = Path(os.environ.get("PANEL_DATA_DIR", "/var/lib/painel"))
    try:
        wanted.mkdir(parents=True, exist_ok=True)
        probe = wanted / ".write-test"
        probe.touch()
        probe.unlink()
        return wanted
    except OSError:
        fallback = Path(__file__).resolve().parent.parent / "data"
        fallback.mkdir(parents=True, exist_ok=True)
        log.warning("Sem permissão em %s; usando %s", wanted, fallback)
        return fallback


DATA_DIR = _data_dir()

DEFAULTS: dict = {
    # Parâmetros do consumo estimado, usado só quando não há sensor de potência.
    "power_idle_w": 15.0,
    "power_max_w": 65.0,
    # Resolver o nome (DNS reverso) dos destinos de rede.
    "resolve_dns": True,
    # Recurso beta: aba para leitores/gravadores de fita LTO e CD/DVD.
    "beta_media_drives": False,
    # Aba Energia: preço do kWh e símbolo da moeda usado nos custos.
    "energy_price_per_kwh": 0.0,
    "energy_currency": "R$",
}

LIMITS: dict[str, tuple[float, float]] = {
    "power_idle_w": (0.0, 5000.0),
    "power_max_w": (1.0, 10000.0),
    "energy_price_per_kwh": (0.0, 100000.0),
}

CURRENCY_RE = re.compile(r"^[^<>{}\"'&\\]{1,6}$")


HEX_COLOR = re.compile(r"^#[0-9a-fA-F]{6}$")


class UserPrefs:
    """Preferências por usuário do Debian (hoje só a cor principal), guardadas no servidor."""

    def __init__(self, path: Path | None = None) -> None:
        self._path = path or (DATA_DIR / "users.json")
        self._lock = threading.Lock()
        self._data: dict[str, dict] = {}
        try:
            raw = json.loads(self._path.read_text())
            if isinstance(raw, dict):
                self._data = {k: v for k, v in raw.items() if isinstance(k, str) and isinstance(v, dict)}
        except (OSError, ValueError):
            pass

    def get(self, user: str) -> dict:
        with self._lock:
            accent = self._data.get(user, {}).get("accent")
            return {"accent": accent if isinstance(accent, str) and HEX_COLOR.match(accent) else None}

    def set_accent(self, user: str, accent: str | None) -> dict:
        if accent is not None and not HEX_COLOR.match(accent):
            raise ValueError("accent: use uma cor no formato #rrggbb")
        with self._lock:
            entry = self._data.setdefault(user, {})
            if accent is None:
                entry.pop("accent", None)
                if not entry:
                    self._data.pop(user, None)
            else:
                entry["accent"] = accent.lower()
            try:
                tmp = self._path.with_suffix(".tmp")
                tmp.write_text(json.dumps(self._data, indent=2))
                os.replace(tmp, self._path)
            except OSError as exc:
                log.warning("Não foi possível salvar as preferências: %s", exc)
        return self.get(user)


class Settings:
    def __init__(self, path: Path | None = None) -> None:
        self._path = path or (DATA_DIR / "settings.json")
        self._lock = threading.Lock()
        self._data = dict(DEFAULTS)
        self._load()

    def _load(self) -> None:
        try:
            raw = json.loads(self._path.read_text())
        except (OSError, ValueError):
            return
        if isinstance(raw, dict):
            for key, default in DEFAULTS.items():
                if key in raw and isinstance(raw[key], type(default)):
                    self._data[key] = raw[key]

    def get(self) -> dict:
        with self._lock:
            return dict(self._data)

    def update(self, patch: dict) -> dict:
        clean: dict = {}
        for key, value in patch.items():
            if key not in DEFAULTS:
                continue
            default = DEFAULTS[key]
            if isinstance(default, bool):
                if not isinstance(value, bool):
                    raise ValueError(f"{key}: esperado verdadeiro ou falso")
                clean[key] = value
            elif isinstance(default, str):
                if not isinstance(value, str):
                    raise ValueError(f"{key}: esperado um texto")
                value = value.strip()
                if not CURRENCY_RE.match(value):
                    raise ValueError(f"{key}: use um símbolo curto (até 6 caracteres), ex.: R$, $, €")
                clean[key] = value
            else:
                if isinstance(value, bool) or not isinstance(value, (int, float)):
                    raise ValueError(f"{key}: esperado um número")
                low, high = LIMITS[key]
                if not low <= float(value) <= high:
                    raise ValueError(f"{key}: use um valor entre {low:g} e {high:g}")
                clean[key] = float(value)
        with self._lock:
            merged = {**self._data, **clean}
            if merged["power_max_w"] < merged["power_idle_w"]:
                raise ValueError("power_max_w: não pode ser menor que power_idle_w")
            self._data = merged
            try:
                tmp = self._path.with_suffix(".tmp")
                tmp.write_text(json.dumps(self._data, indent=2))
                os.replace(tmp, self._path)
            except OSError as exc:
                log.warning("Não foi possível salvar as configurações: %s", exc)
            return dict(self._data)
