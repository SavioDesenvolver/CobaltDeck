"""Contador de energia: integra o consumo (W) ao longo do tempo e calcula custos.

O amostrador de 1 s (`collectors.system.Sampler`) entrega a potência do melhor
sensor disponível — IPMI primeiro, depois RAPL, hwmon, bateria e estimativa.
Este módulo integra essa potência no tempo e guarda baldes por hora:

- ``DATA_DIR/energy_history.jsonl`` — baldes de horas fechadas (uma linha por hora);
- ``DATA_DIR/energy_current.json`` — balde da hora em curso, reescrito a cada flush.

Cada balde guarda também o preço do kWh vigente naquele momento, para que
mudanças de tarifa não reescrevam o passado. As agregações (dia, semana, mês,
ano e perfil por hora do dia) são funções puras, para facilitar os testes.
Tudo usa o fuso horário local do servidor.
"""
from __future__ import annotations

import json
import logging
import os
import threading
import time
from collections import defaultdict
from datetime import date, datetime
from pathlib import Path
from typing import Callable, Iterable

log = logging.getLogger("painel.energy")

RETENTION_DAYS = 730  # ~2 anos de baldes horários
INTEGRATE_INTERVAL = 5.0  # s entre integrações
MAX_CREDIT_S = 25.0  # lacuna maior que isso não é creditada (servidor suspenso, etc.)


def hour_start(ts: float) -> float:
    """Início (epoch) da hora de ``ts``."""
    return float(int(ts // 3600) * 3600)


def _bucket_cost_kwh(bucket: dict, current_price: float) -> float:
    """Custo por kWh do balde: o preço vigente na gravação, ou o atual se aquele era 0."""
    price = bucket.get("price") or 0.0
    return price if price > 0 else max(current_price, 0.0)


def _bucket_kwh(bucket: dict) -> float:
    return max(0.0, float(bucket.get("wh") or 0.0)) / 1000.0


def _local_midnight(ts: float) -> float:
    st = time.localtime(ts)
    return time.mktime((st.tm_year, st.tm_mon, st.tm_mday, 0, 0, 0, st.tm_wday, st.tm_yday, -1))


def _day_key(ts: float) -> str:
    return time.strftime("%Y-%m-%d", time.localtime(ts))


# --------------------------------------------------------------------------
# Agregações (funções puras)
# --------------------------------------------------------------------------
def aggregate(buckets: Iterable[dict], grouping: str, current_price: float) -> list[dict]:
    """Agrupa baldes horários por dia, semana, mês, ano ou hora crua.

    Cada ponto devolvido tem ``t`` (epoch do início do período), ``key``
    (identificador textual), ``kwh``, ``cost``, ``wmax`` e ``hours``.
    """
    groups: dict = {}
    for bucket in buckets:
        h = float(bucket["h"])
        if grouping == "hour":
            t, key = h, time.strftime("%Y-%m-%dT%H:00", time.localtime(h))
        else:
            lt = time.localtime(h)
            if grouping == "day":
                t = _local_midnight(h)
                key = time.strftime("%Y-%m-%d", lt)
            elif grouping == "week":
                iso = date.fromtimestamp(h).isocalendar()
                t = time.mktime(datetime.strptime(f"{iso[0]}-{iso[1]:02d}-1", "%G-%V-%u").timetuple())
                key = f"{iso[0]}-W{iso[1]:02d}"
            elif grouping == "month":
                t = time.mktime((lt.tm_year, lt.tm_mon, 1, 0, 0, 0, 0, 0, -1))
                key = time.strftime("%Y-%m", lt)
            elif grouping == "year":
                t = time.mktime((lt.tm_year, 1, 1, 0, 0, 0, 0, 0, -1))
                key = time.strftime("%Y", lt)
            else:
                raise ValueError(f"Agrupamento inválido: {grouping!r} (use hour, day, week, month ou year)")
        point = groups.setdefault(t, {"t": t, "key": key, "wh": 0.0, "cost": 0.0, "wmax": 0.0, "hours": 0})
        point["wh"] += float(bucket.get("wh") or 0.0)
        point["cost"] += _bucket_kwh(bucket) * _bucket_cost_kwh(bucket, current_price)
        point["wmax"] = max(point["wmax"], float(bucket.get("wmax") or 0.0))
        point["hours"] += 1
    out = sorted(groups.values(), key=lambda p: p["t"])
    for p in out:
        p["kwh"] = round(p.pop("wh") / 1000.0, 4)
        p["cost"] = round(p["cost"], 4)
        p["wmax"] = round(p["wmax"], 1)
    return out


def profile_by_hour(buckets: Iterable[dict], current_price: float) -> dict:
    """Perfil por hora do dia (0-23) ao longo do período dos baldes informados.

    Devolve médias por dia com dados — comparáveis mesmo se o servidor ficou
    desligado em algum dia — o total do período e o horário de pico de gasto.
    """
    totals = defaultdict(float)
    days_by_hour: dict[int, set[str]] = defaultdict(set)
    for bucket in buckets:
        hour = time.localtime(float(bucket["h"])).tm_hour
        totals[hour] += float(bucket.get("wh") or 0.0)
        days_by_hour[hour].add(_day_key(float(bucket["h"])))
    all_days: set[str] = set()
    for days in days_by_hour.values():
        all_days |= days
    n_days = len(all_days)

    rows = []
    peak: dict | None = None
    for hour in range(24):
        kwh_total = totals.get(hour, 0.0) / 1000.0
        kwh_avg = kwh_total / n_days if n_days else 0.0
        cost_total = kwh_total * max(current_price, 0.0)
        row = {
            "hour": hour,
            "kwh_total": round(kwh_total, 4),
            "kwh_avg": round(kwh_avg, 5),
            "cost_total": round(cost_total, 4),
            "cost_avg": round(kwh_avg * max(current_price, 0.0), 5),
        }
        rows.append(row)
        if n_days and (peak is None or row["cost_avg"] > peak["cost_avg"]):
            peak = row
    return {"days": n_days, "rows": rows, "peak": peak}


def _sum_range(buckets: Iterable[dict], lo: float, current_price: float) -> dict:
    kwh = 0.0
    cost = 0.0
    for bucket in buckets:
        if float(bucket["h"]) >= lo:
            kwh += _bucket_kwh(bucket)
            cost += _bucket_kwh(bucket) * _bucket_cost_kwh(bucket, current_price)
    return {"kwh": round(kwh, 4), "cost": round(cost, 4)}


# --------------------------------------------------------------------------
# Gravação
# --------------------------------------------------------------------------
class EnergyRecorder(threading.Thread):
    """Integra a potência do amostrador e mantém os baldes horários em disco."""

    def __init__(
        self,
        sampler,
        settings: Callable[[], dict],
        data_dir: Path,
        interval: float = INTEGRATE_INTERVAL,
    ) -> None:
        super().__init__(daemon=True, name="energy")
        self._sampler = sampler
        self._settings = settings
        self._interval = interval
        self._dir = Path(data_dir)
        self._hist_path = self._dir / "energy_history.jsonl"
        self._cur_path = self._dir / "energy_current.json"
        self._lock = threading.RLock()
        self._stop_event = threading.Event()
        self._buckets: dict[float, dict] = {}
        self._current: dict | None = None
        self._dirty_history = False
        self._prev: tuple[float, float, str] | None = None  # (ts, w, label)
        self._last_flush = 0.0

    # -- disco -------------------------------------------------------------
    def _load(self) -> None:
        try:
            with self._hist_path.open(encoding="utf-8") as fh:
                for line in fh:
                    line = line.strip()
                    if not line:
                        continue
                    try:
                        bucket = json.loads(line)
                        self._buckets[float(bucket["h"])] = bucket
                    except (ValueError, KeyError, TypeError):
                        continue
        except OSError:
            pass
        try:
            raw = json.loads(self._cur_path.read_text(encoding="utf-8"))
            h = float(raw["h"])
            if h in self._buckets:
                # Balde já fechado no histórico: o da hora corrente recomeça.
                self._current = None
            else:
                self._buckets[h] = raw
                self._current = raw
        except (OSError, ValueError, KeyError, TypeError):
            self._current = None
        log.info("Energia: %d baldes horários carregados de %s", len(self._buckets), self._hist_path.name)

    def _append_history(self, bucket: dict) -> None:
        try:
            with self._hist_path.open("a", encoding="utf-8") as fh:
                fh.write(json.dumps(bucket, separators=(",", ":")) + "\n")
        except OSError as exc:
            log.warning("Não foi possível gravar o histórico de energia: %s", exc)

    def _write_current(self) -> None:
        try:
            if not self._current:
                return  # nada em curso: o eventual arquivo antigo é mesclado no próximo boot
            tmp = self._cur_path.with_suffix(".tmp")
            tmp.write_text(json.dumps(self._current, separators=(",", ":")), encoding="utf-8")
            os.replace(tmp, self._cur_path)
        except OSError as exc:
            log.warning("Não foi possível gravar o balde de energia atual: %s", exc)

    def _rewrite_history(self) -> None:
        try:
            tmp = self._hist_path.with_suffix(".tmp")
            with tmp.open("w", encoding="utf-8") as fh:
                for h in sorted(self._buckets):
                    fh.write(json.dumps(self._buckets[h], separators=(",", ":")) + "\n")
            os.replace(tmp, self._hist_path)
        except OSError as exc:
            log.warning("Não foi possível reescrever o histórico de energia: %s", exc)

    # -- integração --------------------------------------------------------
    def _integrate(self, now: float) -> None:
        sample = self._sampler.latest
        if not sample or sample.get("power") is None:
            self._prev = None
            return
        power = sample["power"]
        w = power.get("w")
        if w is None:
            self._prev = None
            return
        ts = float(sample.get("ts") or now)
        cfg = self._settings()
        with self._lock:
            prev = self._prev
            credited = False
            if prev and 0 < ts - prev[0] <= MAX_CREDIT_S:
                dt_h = (ts - prev[0]) / 3600.0
                h = hour_start(ts)
                # Média trapezoidal entre as duas leituras.
                wh = (prev[1] + w) / 2.0 * dt_h
                bucket = self._buckets.get(h)
                if bucket is None or bucket is not self._current:
                    self._close_current_locked()
                    bucket = {
                        "h": h,
                        "wh": 0.0,
                        "wmax": 0.0,
                        "n": 0,
                        "src": power.get("label") or "",
                        "price": cfg.get("energy_price_per_kwh", 0.0),
                    }
                    self._buckets[h] = bucket
                    self._current = bucket
                bucket["wh"] = bucket.get("wh", 0.0) + wh
                bucket["wmax"] = max(bucket.get("wmax") or 0.0, w)
                bucket["n"] = bucket.get("n", 0) + 1
                bucket["src"] = power.get("label") or bucket.get("src") or ""
                credited = True
            self._prev = (ts, w, power.get("label") or "")
            if not credited and self._current and hour_start(ts) > self._current["h"]:
                # Lacuna atravessou a virada de hora: fecha o balde antigo sem dados novos.
                self._close_current_locked()

    def _close_current_locked(self) -> None:
        """Fecha o balde em curso: vai para o histórico e é podado o acervo."""
        if self._current and self._current.get("n"):
            self._append_history(self._current)
        self._current = None
        cutoff = hour_start(time.time()) - RETENTION_DAYS * 86400
        stale = [h for h in self._buckets if h < cutoff]
        if stale:
            for h in stale:
                self._buckets.pop(h, None)
            self._dirty_history = True
        if self._dirty_history:
            self._rewrite_history()
            self._dirty_history = False

    def _flush(self, now: float, force: bool = False) -> None:
        with self._lock:
            if force or now - self._last_flush >= 30.0:
                self._write_current()
                self._last_flush = now

    # -- ciclo -------------------------------------------------------------
    def run(self) -> None:
        self._stop_event.clear()  # permite reiniciar após um stop_flush()
        with self._lock:
            self._load()
        self._flush(time.time(), force=True)
        next_tick = time.monotonic()
        while not self._stop_event.is_set():
            now = time.time()
            try:
                self._integrate(now)
                # Hora virou? Fecha o balde anterior.
                with self._lock:
                    if self._current and hour_start(now) > self._current["h"]:
                        self._close_current_locked()
                self._flush(now)
            except Exception:  # noqa: BLE001 - uma falha não pode matar o contador
                log.exception("Falha ao integrar energia")
            next_tick += self._interval
            delay = next_tick - time.monotonic()
            if delay < 0:
                next_tick = time.monotonic()
                delay = 0
            self._stop_event.wait(delay)

    def flush_now(self) -> None:
        """Grava o balde em curso sem parar a thread (usado no desligamento)."""
        self._flush(time.time(), force=True)

    def stop_flush(self) -> None:
        """Para a thread e grava o balde em curso (uso administrativo)."""
        self._stop_event.set()
        self.join(timeout=3)
        self._flush(time.time(), force=True)

    # -- consultas ---------------------------------------------------------
    def _all(self) -> list[dict]:
        with self._lock:
            return list(self._buckets.values())

    def _since_ts(self, buckets: list[dict]) -> float | None:
        return min((float(b["h"]) for b in buckets), default=None)

    def summary(self) -> dict:
        cfg = self._settings()
        price = max(float(cfg.get("energy_price_per_kwh", 0.0)), 0.0)
        currency = cfg.get("energy_currency", "R$")
        buckets = self._all()
        sample = self._sampler.latest
        power = dict(sample["power"]) if sample and sample.get("power") else None
        now = time.time()
        local = time.localtime(now)
        today_start = _local_midnight(now)
        month_start = time.mktime((local.tm_year, local.tm_mon, 1, 0, 0, 0, 0, 0, -1))
        year_start = time.mktime((local.tm_year, 1, 1, 0, 0, 0, 0, 0, -1))
        out = {
            "recording": True,
            "since": self._since_ts(buckets),
            "price": price,
            "currency": currency,
            "power": power,
            "cost_per_hour": round((power["w"] / 1000.0) * price, 4) if power and power.get("w") is not None else None,
            "cost_per_day_projected": round((power["w"] / 1000.0) * price * 24, 2) if power and power.get("w") is not None else None,
            "today": _sum_range(buckets, today_start, price),
            "month": _sum_range(buckets, month_start, price),
            "year": _sum_range(buckets, year_start, price),
            "total": _sum_range(buckets, 0.0, price),
        }
        return out

    def history(self, grouping: str, days: int) -> dict:
        if grouping not in ("hour", "day", "week", "month", "year"):
            raise ValueError("Agrupamento inválido.")
        price = max(float(self._settings().get("energy_price_per_kwh", 0.0)), 0.0)
        buckets = self._all()
        lo = time.time() - days * 86400
        buckets = [b for b in buckets if float(b["h"]) >= hour_start(lo)]
        points = aggregate(buckets, grouping, price)
        return {
            "grouping": grouping,
            "price": price,
            "currency": self._settings().get("energy_currency", "R$"),
            "since": self._since_ts(buckets),
            "points": points,
        }

    def profile(self, days: int) -> dict:
        price = max(float(self._settings().get("energy_price_per_kwh", 0.0)), 0.0)
        lo = hour_start(time.time() - days * 86400)
        buckets = [b for b in self._all() if float(b["h"]) >= lo]
        out = profile_by_hour(buckets, price)
        out["currency"] = self._settings().get("energy_currency", "R$")
        out["days_window"] = days
        return out
