"""Testes do leitor de potência: prioridade, cache e ausência de oscilação."""
import time

from app.collectors.system import PowerReader


def _settings() -> dict:
    return {"power_idle_w": 20.0, "power_max_w": 80.0}


def test_estimativa_so_aparece_sem_sensor_real():
    out = PowerReader._select_power(
        None, None, None, None, None, False, 50.0, 20.0, 80.0,
    )
    assert out["estimated"] is True
    assert out["label"] == "Estimado pela carga da CPU"
    assert out["w"] == 50.0


def test_sensor_presente_nunca_cai_para_estimativa():
    out = PowerReader._select_power(
        None, None, None, None, (123.0, "RAPL (CPU e RAM)"), True, 100.0, 15.0, 65.0,
    )
    assert out == {"w": 123.0, "label": "RAPL (CPU e RAM)", "estimated": False}

    out = PowerReader._select_power(
        None, None, None, None, None, True, 100.0, 15.0, 65.0,
    )
    assert out == {
        "w": 0.0,
        "label": "Sensor de energia (inicializando)",
        "estimated": False,
    }


def test_ipmi_tem_prioridade_sobre_rapl():
    out = PowerReader._select_power(
        (150.0, "IPMI (máquina inteira)"),
        (80.0, "RAPL (CPU e RAM)"),
        None, None, None, True, 50.0, 15.0, 65.0,
    )
    assert out["label"] == "IPMI (máquina inteira)"
    assert out["w"] == 150.0
    assert out["estimated"] is False


def test_ipmi_sobrevive_a_falha_transitoria_dentro_da_carencia():
    reader = PowerReader(_settings)
    reader._ipmi_started = True  # não inicia a thread durante o teste
    reader._ipmi_value = 148.0
    reader._ipmi_at = time.monotonic()
    assert reader._read_ipmi() == (148.0, "IPMI (máquina inteira)")

    reader._ipmi_at = time.monotonic() - (PowerReader.IPMI_GRACE_S + 5)
    assert reader._read_ipmi() is None


def test_read_reaproveita_ultima_medida_em_falha_transitoria(monkeypatch):
    reader = PowerReader(_settings)
    monkeypatch.setattr(reader, "_read_ipmi", lambda: None)
    monkeypatch.setattr(reader, "_read_rapl", lambda: None)
    monkeypatch.setattr(reader, "_read_hwmon", lambda: None)
    monkeypatch.setattr(reader, "_read_battery", lambda: None)
    monkeypatch.setattr(reader, "_sensor_present", lambda: True)
    reader._last_good = (123.0, "RAPL (CPU e RAM)")

    out = reader.read(100.0)
    assert out == {"w": 123.0, "label": "RAPL (CPU e RAM)", "estimated": False}


def test_rapl_reaproveita_ultima_taxa_quando_sensor_falha(tmp_path):
    reader = PowerReader(_settings)
    zone = tmp_path / "intel-rapl:0"
    zone.mkdir()
    (zone / "energy_uj").write_text("4000000")
    reader._rapl = ("RAPL (teste)", [zone], {zone: 2**32})
    reader._rapl_last = ({zone: 1_000_000}, time.monotonic() - 1.0)

    medido = reader._read_rapl()
    assert medido is not None
    assert medido[1] == "RAPL (teste)"
    assert abs(medido[0] - 3.0) < 0.05

    (zone / "energy_uj").unlink()
    assert reader._read_rapl() == medido
