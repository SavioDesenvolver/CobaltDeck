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
