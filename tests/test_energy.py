"""Testes do contador de energia: integração, persistência, agregações e API."""
import json
import os
import time

os.environ["PANEL_DEV_AUTH"] = "tester:segredo"
os.environ.setdefault("PANEL_DATA_DIR", "/tmp/painel-test-data")

import pytest
from fastapi.testclient import TestClient

from app.energy import EnergyRecorder, aggregate, hour_start, profile_by_hour
from app.main import app


class FakeSampler:
    def __init__(self) -> None:
        self._latest = None

    @property
    def latest(self):
        return self._latest

    def push(self, ts: float, w: float, label: str = "IPMI (máquina inteira)"):
        self._latest = {"ts": ts, "power": {"w": w, "label": label, "estimated": False}}


class FakeSettings:
    def __init__(self, price: float = 0.85, currency: str = "R$") -> None:
        self.price = price
        self.currency = currency

    def __call__(self) -> dict:
        return {
            "energy_price_per_kwh": self.price,
            "energy_currency": self.currency,
        }


def make_recorder(tmp_path, sampler=None, settings=None):
    return EnergyRecorder(
        sampler or FakeSampler(),
        settings or FakeSettings(),
        tmp_path,
        interval=0.05,
    )


# --------------------------------------------------------------------------
# Funções puras
# --------------------------------------------------------------------------
def test_aggregate_by_day_sums_wh_and_cost():
    h1 = hour_start(time.mktime((2026, 12, 1, 10, 0, 0, 0, 0, -1)))
    h2 = hour_start(time.mktime((2026, 12, 1, 11, 0, 0, 0, 0, -1)))
    h3 = hour_start(time.mktime((2026, 12, 2, 9, 0, 0, 0, 0, -1)))
    buckets = [
        {"h": h1, "wh": 100.0, "wmax": 120.0, "n": 720, "src": "IPMI", "price": 1.0},
        {"h": h2, "wh": 50.0, "wmax": 60.0, "n": 720, "src": "IPMI", "price": 1.0},
        {"h": h3, "wh": 200.0, "wmax": 210.0, "n": 720, "src": "IPMI", "price": 2.0},
    ]
    points = aggregate(buckets, "day", current_price=9.99)
    assert len(points) == 2
    assert points[0]["kwh"] == pytest.approx(0.15, abs=1e-6)
    assert points[0]["cost"] == pytest.approx(0.15, abs=1e-6)
    assert points[0]["wmax"] == 120.0
    assert points[0]["hours"] == 2
    # Balde com preço gravado 0 cai para o preço atual; balde com preço tem prioridade.
    points_now = aggregate([b | {"price": 0.0} for b in buckets], "day", current_price=2.0)
    assert points_now[0]["cost"] == pytest.approx(0.3, abs=1e-6)
    assert points_now[1]["cost"] == pytest.approx(0.4, abs=1e-6)


def test_aggregate_by_month_and_year():
    buckets = []
    for hour in (5, 18):
        buckets.append({"h": hour_start(time.mktime((2026, 11, 20, hour, 0, 0, 0, 0, -1))), "wh": 100.0,
                        "wmax": 100.0, "n": 1, "src": "IPMI", "price": 1.0})
        buckets.append({"h": hour_start(time.mktime((2027, 1, 2, hour, 0, 0, 0, 0, -1))), "wh": 300.0,
                        "wmax": 100.0, "n": 1, "src": "IPMI", "price": 1.0})
    months = aggregate(buckets, "month", 1.0)
    assert [p["key"] for p in months] == ["2026-11", "2027-01"]
    assert months[0]["kwh"] == pytest.approx(0.2, abs=1e-6)
    years = aggregate(buckets, "year", 1.0)
    assert [p["key"] for p in years] == ["2026", "2027"]
    assert years[0]["kwh"] == pytest.approx(0.2, abs=1e-6)


def test_aggregate_by_week_and_invalid():
    buckets = [{"h": hour_start(time.mktime((2026, 12, 1, 10, 0, 0, 0, 0, -1))), "wh": 1000.0,
                "wmax": 10.0, "n": 1, "src": "IPMI", "price": 0.0}]
    weeks = aggregate(buckets, "week", 1.0)
    assert len(weeks) == 1
    assert weeks[0]["key"].startswith("2026-W")
    with pytest.raises(ValueError):
        aggregate(buckets, "decade", 1.0)


def test_profile_by_hour_uses_average_per_active_day():
    day1 = time.mktime((2026, 12, 1, 14, 0, 0, 0, 0, -1))
    day2 = time.mktime((2026, 12, 2, 14, 0, 0, 0, 0, -1))
    buckets = [
        {"h": hour_start(day1), "wh": 100.0, "wmax": 100.0, "n": 1, "src": "", "price": 1.0},
        {"h": hour_start(day2), "wh": 300.0, "wmax": 100.0, "n": 1, "src": "", "price": 1.0},
    ]
    prof = profile_by_hour(buckets, 1.0)
    assert prof["days"] == 2
    row14 = prof["rows"][14]
    assert row14["kwh_total"] == pytest.approx(0.4, abs=1e-6)
    assert row14["kwh_avg"] == pytest.approx(0.2, abs=1e-6)
    assert row14["cost_avg"] == pytest.approx(0.2, abs=1e-6)
    assert prof["peak"]["hour"] == 14
    # Sem dados: sem pico e zeros.
    empty = profile_by_hour([], 1.0)
    assert empty["days"] == 0 and empty["peak"] is None


# --------------------------------------------------------------------------
# Recorder: integração, virada de hora e persistência
# --------------------------------------------------------------------------
def test_recorder_integrates_and_persists(tmp_path):
    sampler = FakeSampler()
    rec = make_recorder(tmp_path, sampler)
    base = hour_start(time.time()) + 100  # dentro da hora corrente
    sampler.push(base, 100.0)
    rec._integrate(base)
    sampler.push(base + 5, 200.0)  # média 150 W por 5 s = 0,2083 Wh
    rec._integrate(base + 5)
    rec._flush(base + 5, force=True)
    snap = rec.summary()
    total_kwh = round((100 + 200) / 2 * 5 / 3600 / 1000, 4)
    assert snap["total"]["kwh"] == total_kwh
    assert snap["cost_per_hour"] == pytest.approx(0.2 * 0.85, abs=1e-9)
    # Persistência: balde em curso salvo e recarregado em outra instância.
    assert (tmp_path / "energy_current.json").exists()
    rec2 = make_recorder(tmp_path, sampler)
    rec2._load()
    assert rec2.summary()["total"]["kwh"] == total_kwh


def test_recorder_closes_hour_and_appends_history(tmp_path):
    sampler = FakeSampler()
    rec = make_recorder(tmp_path, sampler)
    past_hour = hour_start(time.time()) - 7200
    sampler.push(past_hour + 60, 1000.0)
    rec._integrate(past_hour + 60)
    sampler.push(past_hour + 80, 1000.0)
    rec._integrate(past_hour + 80)
    # A amostra seguinte já é da hora corrente, mas vem depois de uma lacuna:
    # fecha o balde antigo no histórico e não credita a lacuna.
    sampler.push(hour_start(time.time()) + 10, 500.0)
    rec._integrate(hour_start(time.time()) + 10)
    with (tmp_path / "energy_history.jsonl").open() as fh:
        lines = [json.loads(l) for l in fh if l.strip()]
    assert len(lines) == 1
    assert lines[0]["h"] == past_hour
    assert lines[0]["wh"] > 0
    assert lines[0]["price"] == 0.85
    assert rec._current is None  # lacuna não abriu balde novo
    # Par de amostras dentro da janela de crédito: nasce o balde da hora corrente.
    sampler.push(hour_start(time.time()) + 20, 500.0)
    rec._integrate(hour_start(time.time()) + 20)
    sampler.push(hour_start(time.time()) + 25, 500.0)
    rec._integrate(hour_start(time.time()) + 25)
    assert rec._current and rec._current["h"] == hour_start(time.time())


def test_recorder_ignores_big_gaps(tmp_path):
    sampler = FakeSampler()
    rec = make_recorder(tmp_path, sampler)
    base = hour_start(time.time()) + 50
    sampler.push(base, 1000.0)
    rec._integrate(base)
    # 10 minutos depois: lacuna não pode ser creditada como consumo.
    sampler.push(base + 600, 1000.0)
    rec._integrate(base + 600)
    assert rec.summary()["total"]["kwh"] == pytest.approx(0.0, abs=1e-12)


def test_recorder_without_samples_is_safe(tmp_path):
    rec = make_recorder(tmp_path)
    rec._integrate(time.time())
    snap = rec.summary()
    assert snap["power"] is None and snap["cost_per_hour"] is None
    assert snap["total"]["kwh"] == 0.0


def test_recorder_prunes_buckets_older_than_retention(tmp_path):
    sampler = FakeSampler()
    rec = make_recorder(tmp_path, sampler)
    old = hour_start(time.time()) - 731 * 86400  # além dos ~2 anos de retenção
    recent = hour_start(time.time()) - 3600
    with rec._lock:
        rec._buckets[old] = {"h": old, "wh": 100.0, "wmax": 100.0, "n": 1, "src": "", "price": 1.0}
        rec._buckets[recent] = {"h": recent, "wh": 100.0, "wmax": 100.0, "n": 1, "src": "", "price": 1.0}
        rec._close_current_locked()  # qualquer fechamento dispara a poda
    assert old not in rec._buckets
    assert recent in rec._buckets
    # O arquivo é reescrito sem o balde podado.
    hs = [json.loads(l)["h"] for l in (tmp_path / "energy_history.jsonl").open() if l.strip()]
    assert old not in hs and recent in hs


def test_flush_now_persists_current_bucket(tmp_path):
    sampler = FakeSampler()
    rec = make_recorder(tmp_path, sampler)
    base = hour_start(time.time()) + 50
    sampler.push(base, 100.0)
    rec._integrate(base)
    sampler.push(base + 5, 150.0)
    rec._integrate(base + 5)
    rec.flush_now()
    data = json.loads((tmp_path / "energy_current.json").read_text())
    assert data["wh"] > 0 and data["n"] == 1


# --------------------------------------------------------------------------
# API
# --------------------------------------------------------------------------
@pytest.fixture()
def client():
    with TestClient(app) as c:
        yield c


def login(c):
    r = c.post("/api/login", json={"username": "tester", "password": "segredo"})
    assert r.status_code == 200
    return r


def test_energy_endpoints_require_login(client):
    for path in ("/api/energy/summary", "/api/energy/history", "/api/energy/profile"):
        assert client.get(path).status_code == 401


def test_energy_endpoints_shapes(client):
    login(client)
    summary = client.get("/api/energy/summary").json()
    assert set(summary) >= {"power", "price", "currency", "today", "month", "year", "total"}
    assert summary["currency"]
    assert set(summary["today"]) == {"kwh", "cost"}
    history = client.get("/api/energy/history?grouping=day&days=7").json()
    assert history["grouping"] == "day" and isinstance(history["points"], list)
    assert client.get("/api/energy/history?grouping=bimestral").status_code == 422
    profile = client.get("/api/energy/profile?days=7").json()
    assert len(profile["rows"]) == 24
    assert all(r["hour"] == i for i, r in enumerate(profile["rows"]))


def test_energy_settings_validation(client):
    login(client)
    ok = client.post("/api/settings", json={"energy_price_per_kwh": 0.95, "energy_currency": "US$"})
    assert ok.status_code == 200
    body = ok.json()["settings"]
    assert body["energy_price_per_kwh"] == 0.95
    assert body["energy_currency"] == "US$"
    assert client.post("/api/settings", json={"energy_currency": "<script>"}).status_code == 422
    assert client.post("/api/settings", json={"energy_currency": "moeda comprida"}).status_code == 422
    assert client.post("/api/settings", json={"energy_price_per_kwh": -1}).status_code == 422
    # volta o padrão para não vazar estado entre testes
    client.post("/api/settings", json={"energy_price_per_kwh": 0.0, "energy_currency": "R$"})
