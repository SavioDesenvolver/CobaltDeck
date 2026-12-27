"""Testes da API com login de desenvolvimento."""
import os
import time

os.environ["PANEL_DEV_AUTH"] = "tester:segredo"
os.environ.setdefault("PANEL_DATA_DIR", "/tmp/painel-test-data")

import pytest
from fastapi.testclient import TestClient

from app import auth
from app.main import app


@pytest.fixture()
def client():
    with TestClient(app) as c:
        yield c


def login(c):
    r = c.post("/api/login", json={"username": "tester", "password": "segredo"})
    assert r.status_code == 200
    return r


def test_requires_login(client):
    for path in (
        "/api/system", "/api/disks", "/api/processes", "/api/settings",
        "/api/network/processes", "/api/files/list", "/api/files/places",
        "/api/files/mounts", "/api/transfers",
    ):
        assert client.get(path).status_code == 401


def test_bad_password(client):
    auth.throttle.success("testclient")
    r = client.post("/api/login", json={"username": "tester", "password": "errada"})
    assert r.status_code == 401


def test_index_and_headers(client):
    r = client.get("/")
    assert r.status_code == 200
    assert "default-src 'self'" in r.headers["content-security-policy"]


def test_overview_data(client):
    login(client)
    system = client.get("/api/system").json()
    assert system["os_pretty"] and system["kernel"]
    time.sleep(2.2)
    with client.websocket_connect("/ws/metrics") as ws:
        hello = ws.receive_json()
        assert hello["type"] == "hello" and hello["history"]
        sample = ws.receive_json()
        assert sample["type"] == "sample"
        assert 0 <= sample["cpu"] <= 100
        assert sample["ram"]["total"] > 0
        assert sample["power"]["w"] is not None


def test_processes(client):
    login(client)
    rows = client.get("/api/processes?sort=cpu&limit=5").json()["rows"]
    assert 0 < len(rows) <= 5
    mem = client.get("/api/processes?sort=mem&limit=5").json()["rows"]
    assert mem[0]["rss"] >= mem[-1]["rss"]
    assert client.get("/api/processes?sort=x").status_code == 422


def test_disks_and_network(client):
    login(client)
    inv = client.get("/api/disks").json()
    assert "disks" in inv and "pools" in inv
    net = client.get("/api/network/processes").json()
    assert "rows" in net


def test_settings(client):
    login(client)
    r = client.post("/api/settings", json={"power_idle_w": 20, "power_max_w": 80})
    assert r.status_code == 200 and r.json()["settings"]["power_max_w"] == 80
    assert client.post("/api/settings", json={"power_idle_w": 90, "power_max_w": 80}).status_code == 422


def test_websocket_rejects_anonymous(client):
    from starlette.websockets import WebSocketDisconnect
    with pytest.raises(WebSocketDisconnect):
        with client.websocket_connect("/ws/metrics"):
            pass


def test_accent_is_saved_per_user(client):
    assert client.get("/api/preferences").status_code == 401
    login(client)
    assert client.post("/api/preferences", json={"accent": "#FF6FAE"}).json() == {"accent": "#ff6fae"}
    assert client.get("/api/preferences").json() == {"accent": "#ff6fae"}
    assert client.post("/api/preferences", json={"accent": "red"}).status_code == 422
    assert client.post("/api/preferences", json={"accent": "#fff; background:url(x)"}).status_code == 422
    assert client.post("/api/preferences", json={"accent": None}).json() == {"accent": None}


def test_accent_differs_between_users(tmp_path):
    from app.config import UserPrefs
    prefs = UserPrefs(tmp_path / "u.json")
    prefs.set_accent("ana", "#38d49a")
    assert prefs.get("bruno") == {"accent": None}
    assert UserPrefs(tmp_path / "u.json").get("ana") == {"accent": "#38d49a"}


def test_forbidden_group_is_reported(client, monkeypatch):
    monkeypatch.setattr(auth, "authenticate", lambda u, p: "forbidden")
    auth.throttle.success("testclient")
    r = client.post("/api/login", json={"username": "tester", "password": "segredo"})
    assert r.status_code == 403 and "grupo" in r.json()["detail"]


def test_files_and_transfers_api(client, tmp_path):
    login(client)
    places = client.get("/api/files/places").json()
    assert "home" in places and "pools" in places and "mounts" in places

    up = client.post(
        f"/api/files/upload?path={tmp_path}",
        files={"file": ("hello.txt", b"conteudo", "text/plain")},
    )
    assert up.status_code == 200 and up.json()["size"] == 8

    listing = client.get(f"/api/files/list?path={tmp_path}").json()
    assert any(e["name"] == "hello.txt" for e in listing["entries"])

    view = client.get(f"/api/files/view?path={tmp_path / 'hello.txt'}")
    assert view.status_code == 200 and view.content == b"conteudo"

    dst = tmp_path / "dest"
    assert client.post("/api/files/mkdir", json={"path": str(tmp_path), "name": "dest"}).status_code == 200
    xfer = client.post("/api/transfers", json={
        "op": "copy",
        "sources": [str(tmp_path / "hello.txt")],
        "dst_dir": str(dst),
    })
    assert xfer.status_code == 200 and xfer.json()["job"]["id"]


def test_terminal_websocket_rejects_anonymous(client):
    from starlette.websockets import WebSocketDisconnect
    with pytest.raises(WebSocketDisconnect):
        with client.websocket_connect("/ws/terminal"):
            pass


@pytest.mark.skipif(os.geteuid() != 0, reason="o PTY do painel assume o usuário via setuid")
def test_terminal_reports_shell_exit_without_waiting_for_client(tmp_path, monkeypatch):
    import asyncio
    import pwd

    from app.terminal import pty_session

    user = pwd.getpwuid(os.getuid())
    shell = tmp_path / "test-shell"
    shell.write_text('#!/bin/sh\n[ -z "$PANEL_AUDIT_TEST_TOKEN" ] || exit 9\nprintf "saída\\n"\nexit 7\n')
    shell.chmod(0o700)
    identity = pwd.struct_passwd((*user[:5], str(tmp_path), str(shell)))
    monkeypatch.setattr(pwd, "getpwnam", lambda _name: identity)
    monkeypatch.setenv("PANEL_AUDIT_TEST_TOKEN", "valor-sintetico")
    messages = []

    class Socket:
        async def receive_text(self):
            await asyncio.Event().wait()

        async def send_json(self, payload):
            messages.append(payload)

    asyncio.run(asyncio.wait_for(pty_session(Socket(), user.pw_name), timeout=5))
    assert "saída" in "".join(msg["data"] for msg in messages if msg["t"] == "d")
    assert messages[-1] == {"t": "exit", "code": 7}


def test_media_beta_gate_and_mock_devices(client, tmp_path, monkeypatch):
    import json
    mock_file = tmp_path / "mock_media.json"
    mock_file.write_text(
        json.dumps({
            "tools": {"mt": True, "tar": True, "xorriso": True, "growisofs": False, "eject": True},
            "lto": [{"id": "st0", "device": "/dev/nst0", "model": "IBM ULT3580-HH7", "status": {"online": True, "bot": True}}],
            "optical": [{"id": "sr0", "device": "/dev/sr0", "model": "HL-DT-ST DVDRAM", "capabilities": ["CD-R", "DVD-R"], "media": {"media_present": True, "media_type": "DVD-R", "media_state": "blank"}}],
        }),
        encoding="utf-8",
    )
    monkeypatch.setenv("PANEL_MOCK_MEDIA", str(mock_file))
    login(client)

    client.post("/api/settings", json={"beta_media_drives": False})
    assert client.get("/api/media/devices").status_code == 403
    assert client.get("/api/media/jobs").status_code == 403

    r = client.post("/api/settings", json={"beta_media_drives": True})
    assert r.status_code == 200 and r.json()["settings"]["beta_media_drives"] is True

    devs = client.get("/api/media/devices")
    assert devs.status_code == 200
    body = devs.json()
    assert body["lto"][0]["device"] == "/dev/nst0"
    assert body["optical"][0]["device"] == "/dev/sr0"
    assert body["tools"]["xorriso"] is True

    client.post("/api/settings", json={"beta_media_drives": False})


def test_media_job_enqueue_uses_background_thread(client, monkeypatch):
    login(client)
    assert client.post("/api/settings", json={"beta_media_drives": True}).status_code == 200
    monkeypatch.setattr(
        "app.main.media_jobs.enqueue_lto_list",
        lambda **kwargs: {"id": "job-test", "kind": "lto_list", "status": "queued", "params": kwargs},
    )
    response = client.post("/api/media/lto/list", json={"device": "/dev/nst0", "rewind_first": False})
    assert response.status_code == 200
    assert response.json()["job"]["id"] == "job-test"
    assert response.json()["job"]["params"]["device"] == "/dev/nst0"
    client.post("/api/settings", json={"beta_media_drives": False})


def test_ipmi_api(client, tmp_path, monkeypatch):
    import json
    mock_file = tmp_path / "mock_ipmi.json"
    mock_file.write_text(
        json.dumps({
            "bmc": {"manufacturer": "Supermicro", "product": "X11SSH", "firmware": "1.73"},
            "dcmi": {"instant_w": 64.0, "min_w": 45.0, "max_w": 95.0, "avg_w": 62.0},
            "sensors": [
                {"name": "FAN1", "category": "fan", "value": 2400, "unit": "RPM", "status": "ok"},
                {"name": "System Temp", "category": "temp", "value": 37.0, "unit": "degrees C", "status": "ok"},
                {"name": "12V", "category": "voltage", "value": 12.05, "unit": "Volts", "status": "ok"},
            ],
        }),
        encoding="utf-8",
    )
    monkeypatch.setenv("PANEL_MOCK_IPMI", str(mock_file))
    login(client)

    snap = client.get("/api/ipmi").json()
    assert snap["available"] is True
    assert snap["power_w"] == 64.0
    assert snap["fan_avg_rpm"] == 2400

    res = client.post("/api/ipmi/fan", json={"mode": "manual", "target_pct": 70})
    assert res.status_code == 200 and res.json()["fan_control"]["mode"] == "manual"
    assert res.json()["fan_control"]["target_pct"] == 70

    res_auto = client.post("/api/ipmi/fan", json={"mode": "auto"})
    assert res_auto.status_code == 200 and res_auto.json()["fan_control"]["mode"] == "auto"
