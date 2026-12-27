"""Testes do gerenciador de arquivos, montagens e transferências em segundo plano."""
import os
import time
from pathlib import Path

import pytest

from app import files as fm
from app.mounts import MountManager, is_ftp_path, join_ftp_uri, parse_ftp_uri
from app.transfers import TransferManager


def test_ftp_uri_helpers():
    assert is_ftp_path("ftp://ftp-nas/dados/iso")
    assert not is_ftp_path("/srv/dados")
    assert parse_ftp_uri("ftp://ftp-nas/a/b/../c") == ("ftp-nas", "/a/b/../c")
    assert join_ftp_uri("ftp-nas", "sub/file.txt") == "ftp://ftp-nas/sub/file.txt"


def test_ftp_download_connection_failure_leaves_no_tempfile(tmp_path, monkeypatch):
    class UnavailableMount:
        def open_ftp(self, _id):
            raise OSError("FTP indisponível")

    monkeypatch.setattr(fm.tempfile, "tempdir", str(tmp_path))
    with pytest.raises(OSError, match="FTP indisponível"):
        fm.ftp_download_to_temp("ftp://teste/exemplo.txt", UnavailableMount())
    assert list(tmp_path.iterdir()) == []


def test_local_file_ops(tmp_path):
    mounts = MountManager(path=tmp_path / "mounts.json", mount_root=tmp_path / "mnt")
    root = tmp_path / "fs"
    root.mkdir()

    # Criar pasta válida e rejeitar nomes inválidos
    res = fm.make_dir(str(root), "docs", "tester", mounts)
    assert res["ok"] is True
    assert (root / "docs").is_dir()
    assert "error" in fm.make_dir(str(root), "../fora", "tester", mounts)
    assert "error" in fm.make_dir(str(root), "a/b", "tester", mounts)

    # Criar arquivo de texto e listar
    sample = root / "docs" / "nota.conf"
    sample.write_text("porta=9443\n", encoding="utf-8")
    listing = fm.list_dir(str(root / "docs"), mounts)
    assert len(listing["entries"]) == 1
    entry = listing["entries"][0]
    assert entry["name"] == "nota.conf"
    assert entry["viewable"] is True
    assert "text/" in entry["mime"]

    # Renomear
    ren = fm.rename_entry(str(sample), "nota2.conf", mounts)
    assert ren["ok"] is True
    assert (root / "docs" / "nota2.conf").is_file()

    # Excluir
    rm = fm.delete_entry(str(root / "docs"), mounts)
    assert rm["ok"] is True
    assert not (root / "docs").exists()


def test_background_copy_and_move(tmp_path):
    mounts = MountManager(path=tmp_path / "mounts.json", mount_root=tmp_path / "mnt")
    mgr = TransferManager(mounts, path=tmp_path / "transfers.json")

    src_dir = tmp_path / "src"
    dst_dir = tmp_path / "dst"
    (src_dir / "sub").mkdir(parents=True)
    dst_dir.mkdir()
    (src_dir / "a.bin").write_bytes(b"abc" * 1000)
    (src_dir / "sub" / "b.txt").write_text("ola", encoding="utf-8")

    # Cópia recursiva em segundo plano
    job = mgr.enqueue(op="copy", sources=[str(src_dir)], dst_dir=str(dst_dir), user="tester")
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        cur = next(j for j in mgr.list_jobs() if j["id"] == job["id"])
        if cur["status"] in ("done", "error"):
            break
        time.sleep(0.05)

    assert cur["status"] == "done"
    assert (dst_dir / "src" / "a.bin").read_bytes() == b"abc" * 1000
    assert (dst_dir / "src" / "sub" / "b.txt").read_text(encoding="utf-8") == "ola"
    assert (src_dir / "a.bin").exists()

    # Mover arquivo em segundo plano
    dst2 = tmp_path / "dst2"
    dst2.mkdir()
    job2 = mgr.enqueue(op="move", sources=[str(src_dir / "a.bin")], dst_dir=str(dst2), user="tester")
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        cur2 = next(j for j in mgr.list_jobs() if j["id"] == job2["id"])
        if cur2["status"] in ("done", "error"):
            break
        time.sleep(0.05)

    assert cur2["status"] == "done"
    assert (dst2 / "a.bin").is_file()
    assert not (src_dir / "a.bin").exists()

    # Persistência no JSON
    mgr2 = TransferManager(mounts, path=tmp_path / "transfers.json")
    assert any(j["id"] == job["id"] for j in mgr2.list_jobs())
