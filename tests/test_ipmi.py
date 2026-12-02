"""Testes do coletor e controlador IPMI (energia, tensões, ventoinhas e PWM)."""
import json

import pytest

from app.collectors import ipmi


def test_parse_mc_info_and_dcmi():
    mc_out = """
    Device ID                 : 32
    IPMI Version              : 2.0
    Manufacturer Name         : Intel Corporation
    Product Name              : S1200BTL
    Firmware Revision         : 1.19
    """
    mc = ipmi.parse_mc_info(mc_out)
    assert mc["manufacturer"] == "Intel Corporation"
    assert mc["product"] == "S1200BTL"
    assert mc["firmware"] == "1.19"
    assert ipmi.detect_vendor_profile(mc["manufacturer"], mc["product"]) == "intel"

    dcmi_out = """
    Instantaneous power reading:                    48 Watts
    Minimum during sampling period:                 35 Watts
    Maximum during sampling period:                112 Watts
    Average power reading over sample period:       52 Watts
    Power measurement:                             Active
    """
    dcmi = ipmi.parse_dcmi_power(dcmi_out)
    assert dcmi["instant_w"] == 48.0
    assert dcmi["min_w"] == 35.0
    assert dcmi["max_w"] == 112.0
    assert dcmi["avg_w"] == 52.0


def test_parse_ipmi_sensors_categories():
    raw = """
    BB +12.0V        | 12.064     | Volts      | ok    | na        | 10.752    | 11.136    | 12.960    | 13.248    | na
    BB +5.0V         | 5.016      | Volts      | ok    | na        | 4.464     | 4.608     | 5.424     | 5.568     | na
    Processor Fan    | 2100.000   | RPM        | ok    | na        | 400.000   | 600.000   | na        | na        | na
    System Fan 1     | 1850.000   | RPM        | ok    | na        | 400.000   | 600.000   | na        | na        | na
    Processor Temp   | 43.000     | degrees C  | ok    | na        | na        | na        | 85.000    | 92.000    | na
    PSU1 Power       | 49.000     | Watts      | ok    | na        | na        | na        | na        | na        | na
    Chassis Intru    | 0x0        | discrete   | ok    | na        | na        | na        | na        | na        | na
    """
    sensors = ipmi.parse_ipmi_sensors(raw)
    assert len(sensors) == 7
    by_name = {s["name"]: s for s in sensors}
    assert by_name["BB +12.0V"]["category"] == "voltage"
    assert by_name["BB +12.0V"]["lcr"] == 10.752
    assert by_name["Processor Fan"]["category"] == "fan"
    assert by_name["Processor Fan"]["value"] == 2100.0
    assert by_name["Processor Temp"]["category"] == "temp"
    assert by_name["PSU1 Power"]["category"] == "power"
    assert by_name["Chassis Intru"]["category"] == "other"


    raw_pt = """
    BMC Board TEMP   | 46,000     | degrees C  | ok    | na        | 5,000     | 10,000    | 105,000   | 114,000   | na
    BB +12.0V        | 11,882     | Volts      | ok    | na        | 10,738    | 11,050    | 12,870    | 13,234    | na
    P1 Therm Margin  | -55,000    | degrees C  | ok    | na        | na        | na        | na        | na        | na
    """
    pt_sensors = ipmi.parse_ipmi_sensors(raw_pt)
    assert pt_sensors[0]["value"] == 46.0
    assert pt_sensors[1]["value"] == 11.882
    assert pt_sensors[1]["lcr"] == 10.738
    assert pt_sensors[2]["value"] == -55.0


def test_ipmi_service_mock_and_fan_state(tmp_path, monkeypatch):
    mock_file = tmp_path / "mock_ipmi.json"
    mock_file.write_text(
        json.dumps({
            "bmc": {"manufacturer": "Dell Inc.", "product": "PowerEdge R730", "firmware": "2.80"},
            "dcmi": {"instant_w": 118.0, "min_w": 90.0, "max_w": 165.0, "avg_w": 115.0},
            "sensors": [
                {"name": "Fan1A", "category": "fan", "value": 3600, "unit": "RPM", "status": "ok"},
                {"name": "Fan2A", "category": "fan", "value": 3400, "unit": "RPM", "status": "ok"},
                {"name": "Inlet Temp", "category": "temp", "value": 26.0, "unit": "degrees C", "status": "ok"},
                {"name": "12V", "category": "voltage", "value": 12.1, "unit": "Volts", "status": "ok"},
            ],
        }),
        encoding="utf-8",
    )
    monkeypatch.setenv("PANEL_MOCK_IPMI", str(mock_file))

    svc = ipmi.IpmiService(state_path=tmp_path / "fan.json", ttl=0)
    snap = svc.snapshot(force=True)
    assert snap["available"] is True
    assert snap["power_w"] == 118.0
    assert snap["fan_avg_rpm"] == 3500
    assert snap["temp_max_c"] == 26.0
    assert snap["fan_control"]["detected_profile"] == "dell"
    assert len(snap["history"]) == 1

    # Modo manual (velocidade objetiva)
    ctl = svc.set_fan(mode="manual", target_pct=65)
    assert ctl["mode"] == "manual"
    assert ctl["target_pct"] == 65

    # Clamping de segurança (10..100)
    assert svc.set_fan(mode="manual", target_pct=3)["target_pct"] == 10
    assert svc.set_fan(mode="manual", target_pct=150)["target_pct"] == 100

    # Volta para automático
    ctl_auto = svc.set_fan(mode="auto")
    assert ctl_auto["mode"] == "auto"

    # Rejeita modo inválido
    with pytest.raises(ValueError):
        svc.set_fan(mode="turbo")


def test_unknown_bmc_requires_explicit_fan_profile(tmp_path, monkeypatch):
    mock_file = tmp_path / "mock_unknown.json"
    mock_file.write_text(json.dumps({
        "bmc": {"manufacturer": "Fabricante Desconhecido", "product": "Placa X"},
        "sensors": [],
    }), encoding="utf-8")
    monkeypatch.setenv("PANEL_MOCK_IPMI", str(mock_file))
    # Isola o DMI e os PWM do kernel da máquina executando o teste
    # (ex.: uma Dell detectaria "dell"; hwmon com PWM devolveria "hwmon").
    monkeypatch.setattr(ipmi, "_read_dmi_board", lambda: "")
    monkeypatch.setattr(ipmi, "_hwmon_pwm_paths", lambda: [])
    svc = ipmi.IpmiService(state_path=tmp_path / "fan.json", ttl=0)
    assert svc.snapshot(force=True)["fan_control"]["detected_profile"] == "unknown"
    with pytest.raises(RuntimeError, match="Selecione explicitamente"):
        svc.set_fan(mode="manual", target_pct=50)
    # Um perfil explícito continua permitido (mock não envia comandos ao hardware).
    assert svc.set_fan(mode="manual", target_pct=50, profile="dell")["profile"] == "dell"


def test_current_sensor_is_not_summed_as_watts(tmp_path, monkeypatch):
    mock_file = tmp_path / "mock_current.json"
    mock_file.write_text(json.dumps({
        "bmc": {"manufacturer": "Dell Inc."},
        "sensors": [
            {"name": "PSU Current", "category": "current", "value": 8.5, "unit": "Amps", "status": "ok"},
        ],
    }), encoding="utf-8")
    monkeypatch.setenv("PANEL_MOCK_IPMI", str(mock_file))
    svc = ipmi.IpmiService(state_path=tmp_path / "fan.json", ttl=0)
    snap = svc.snapshot(force=True)
    assert snap["power_w"] is None
    assert snap["powers"][0]["category"] == "current"
