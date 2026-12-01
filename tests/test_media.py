"""Testes do suporte beta a unidades de fita LTO e leitores/gravadores CD/DVD."""
import json
import threading
import time

import pytest

from app import media as media_mod


def test_device_validation():
    assert media_mod.validate_lto_device("/dev/nst0") == "/dev/nst0"
    assert media_mod.validate_lto_device("st1") == "/dev/st1"
    with pytest.raises(ValueError):
        media_mod.validate_lto_device("/dev/sda")
    with pytest.raises(ValueError):
        media_mod.validate_lto_device("/dev/nst0; rm -rf /")

    assert media_mod.validate_optical_device("/dev/sr0") == "/dev/sr0"
    assert media_mod.validate_optical_device("sr1") == "/dev/sr1"
    with pytest.raises(ValueError):
        media_mod.validate_optical_device("/dev/nvme0n1")


def test_parsers():
    mt_out = """
    SCSI 2 tape drive:
    File number=2, block number=0, partition=0.
    Tape block size 65536 bytes. Density code 0x5c (LTO-7).
    General status bits on (41010000):
     EOF ONLINE WR_PROT IM_REP_EN
    """
    st = media_mod.parse_mt_status(mt_out)
    assert st["online"] is True
    assert st["eof"] is True
    assert st["write_protected"] is True
    assert st["file_number"] == 2
    assert st["block_number"] == 0
    assert st["block_size"] == 65536
    assert st["density"] == "0x5c"

    cd_info = """
    drive name:             sr0
    Can write CD-R:         1
    Can write CD-RW:        1
    Can read DVD:           1
    Can write DVD-R:        1
    Can write DVD-RAM:      0
    """
    caps = media_mod.parse_cdrom_info(cd_info)
    assert caps["sr0"] == ["CD-R", "CD-RW", "DVD", "DVD-R"]

    udev_out = """
    ID_CDROM_MEDIA=1
    ID_CDROM_MEDIA_DVD_R=1
    ID_CDROM_MEDIA_STATE=blank
    ID_FS_LABEL=BACKUP_2026
    ID_CDROM_MEDIA_SESSION_COUNT=1
    """
    opt = media_mod.parse_udev_optical(udev_out)
    assert opt["media_present"] is True
    assert opt["media_type"] == "DVD-R"
    assert opt["media_state"] == "blank"
    assert opt["writable"] is True
    assert opt["label"] == "BACKUP_2026"

    tar_out = "-rw-r--r-- root/root 1048576 2026-11-29 12:30 backups/db.sql\ndrwxr-xr-x root/root 0 2026-11-29 12:29 backups/\n"
    entries = media_mod.parse_tar_listing(tar_out)
    assert len(entries) == 2
    assert entries[0]["size"] == 1048576 and entries[0]["is_dir"] is False
    assert entries[1]["is_dir"] is True


def test_optical_read_iso_job(tmp_path):
    fake_disc = tmp_path / "disc.bin"
    payload = b"ISO9660-MOCK-DATA-" * 1024
    fake_disc.write_bytes(payload)

    dst_dir = tmp_path / "out"
    dst_dir.mkdir()

    mgr = media_mod.MediaJobManager(path=tmp_path / "media_jobs.json")
    job = mgr._submit(
        kind="optical_read_iso",
        device=str(fake_disc),
        label="Teste ISO",
        user="tester",
        params={"dst_path": str(dst_dir / "backup.iso")},
    )
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        cur = mgr.get_job(job["id"])
        if cur["status"] in ("done", "error"):
            break
        time.sleep(0.05)

    assert cur["status"] == "done"
    assert (dst_dir / "backup.iso").read_bytes() == payload

    # Uma segunda tarefa não pode sobrescrever nem apagar o ISO já existente,
    # mesmo se for criada diretamente, sem a validação do endpoint.
    duplicate = mgr._submit(
        kind="optical_read_iso",
        device=str(fake_disc),
        label="Teste ISO duplicado",
        user="tester",
        params={"dst_path": str(dst_dir / "backup.iso")},
    )
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        duplicate_cur = mgr.get_job(duplicate["id"])
        if duplicate_cur["status"] in ("done", "error"):
            break
        time.sleep(0.05)
    assert duplicate_cur["status"] == "error"
    assert (dst_dir / "backup.iso").read_bytes() == payload


def test_mock_media_inventory(tmp_path, monkeypatch):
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
    inv = media_mod.list_media_inventory()
    assert inv["mock"] is True
    assert inv["lto"][0]["device"] == "/dev/nst0"
    assert inv["optical"][0]["device"] == "/dev/sr0"
    assert inv["tools"]["xorriso"] is True
    assert inv["tools"]["growisofs"] is False


def test_tape_member_validation_and_limits():
    assert media_mod._clean_tape_members(["pasta/arquivo.txt", "./outro"]) == ["pasta/arquivo.txt", "./outro"]
    for unsafe in ("../fora", "/etc/passwd", "pasta/../../fora", ""):
        with pytest.raises(ValueError):
            media_mod._clean_tape_members([unsafe])
    with pytest.raises(ValueError):
        media_mod._optional_int(0, "Fator de bloco", 1, 4096)
    with pytest.raises(ValueError):
        media_mod._optional_int(65, "Velocidade", 1, 64)


def test_lto_write_escapes_option_like_filename(tmp_path, monkeypatch):
    source = tmp_path / "-arquivo"
    source.write_text("dados", encoding="utf-8")
    mgr = media_mod.MediaJobManager(path=tmp_path / "jobs.json")
    commands = []
    monkeypatch.setattr(mgr, "_run_subprocess", lambda _id, cmd, _cancel, on_line=None: commands.append(cmd) or [])

    mgr._exec_lto_write(
        "job1",
        "/dev/nst0",
        {"sources": [str(source)], "mode": "overwrite", "block_factor": None},
        threading.Event(),
    )
    tar_cmd = commands[-1]
    assert "./-arquivo" in tar_cmd
    assert "-arquivo" not in tar_cmd


def test_lto_read_uses_safe_extraction_flags(tmp_path, monkeypatch):
    mgr = media_mod.MediaJobManager(path=tmp_path / "jobs.json")
    commands = []
    monkeypatch.setattr(mgr, "_run_subprocess", lambda _id, cmd, _cancel, on_line=None: commands.append(cmd) or [])
    mgr._exec_lto_read(
        "job1",
        "/dev/nst0",
        {"dst_dir": str(tmp_path), "rewind_first": False, "members": [], "block_factor": None},
        threading.Event(),
    )
    tar_cmd = commands[-1]
    assert "--no-same-owner" in tar_cmd
    assert "--no-same-permissions" in tar_cmd
    assert "--keep-old-files" in tar_cmd
    assert "--keep-directory-symlink" in tar_cmd

