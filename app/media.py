"""Suporte experimental (beta) a leitores/gravadores de fita LTO e CD/DVD.

Fornece:
- Descoberta de unidades de fita SCSI/LTO (/dev/nst*, /dev/st*) e drives ópticos (/dev/sr*).
- Inspeção de status (mt status, udevadm, /proc/sys/dev/cdrom/info, lsblk).
- Controles rápidos síncronos (montar/desmontar CD/DVD, ejetar, fechar bandeja).
- Fila de tarefas em segundo plano no servidor (MediaJobManager) para leitura,
  listagem, gravação em fita LTO (tar/mt), extração de ISO e gravação de CD/DVD
  (xorriso, growisofs, wodim/genisoimage), persistida em DATA_DIR/media_jobs.json.
"""
from __future__ import annotations

import json
import logging
import os
import re
import shutil
import subprocess
import tempfile
import threading
import time
import uuid
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path, PurePosixPath

from .config import DATA_DIR
from .files import _chown_to_user, _validate_entry_name
from .mounts import MOUNT_ROOT

log = logging.getLogger("painel.media")

LTO_DEV_RE = re.compile(r"^/dev/(n?st\d+)$")
OPTICAL_DEV_RE = re.compile(r"^/dev/(sr\d+)$")
TAR_LINE_RE = re.compile(
    r"^([ldrwxpsbcStT-]{10})\s+(\S+)\s+(\d+)\s+(\d{4}-\d{2}-\d{2}\s+\d{2}:\d{2})\s+(.+)$"
)
PCT_RE = re.compile(r"(\d{1,3}(?:[.,]\d+)?)\s*%")

MEDIA_TOOLS = ("mt", "tar", "xorriso", "growisofs", "wodim", "genisoimage", "eject", "mount", "umount")


class CancelledError(Exception):
    pass


def available_tools() -> dict[str, bool]:
    fixture = os.environ.get("PANEL_MOCK_MEDIA")
    if fixture:
        try:
            data = json.loads(Path(fixture).read_text(encoding="utf-8"))
            if isinstance(data.get("tools"), dict):
                return {t: bool(data["tools"].get(t, True)) for t in MEDIA_TOOLS}
        except (OSError, ValueError):
            pass
    return {t: shutil.which(t) is not None for t in MEDIA_TOOLS}


def _run(cmd: list[str], timeout: float = 8.0) -> tuple[int, str, str]:
    try:
        res = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout)
        return res.returncode, res.stdout, res.stderr
    except (OSError, subprocess.SubprocessError) as exc:
        return 1, "", str(exc)


def validate_lto_device(device: str) -> str:
    dev = (device or "").strip()
    if dev and not dev.startswith("/"):
        dev = f"/dev/{dev}"
    if not LTO_DEV_RE.match(dev):
        raise ValueError("Dispositivo de fita inválido. Use /dev/nst0 ou /dev/st0.")
    return dev


def validate_optical_device(device: str) -> str:
    dev = (device or "").strip()
    if dev and not dev.startswith("/"):
        dev = f"/dev/{dev}"
    if not OPTICAL_DEV_RE.match(dev):
        raise ValueError("Drive óptico inválido. Use /dev/sr0, /dev/sr1, etc.")
    return dev


# --------------------------------------------------------------------------
# Parsers puros (facilitam testes unitários sem hardware físico)
# --------------------------------------------------------------------------
def parse_mt_status(text: str | None) -> dict:
    """Interpreta a saída de `mt -f /dev/nstX status`."""
    raw = (text or "").strip()
    upper = raw.upper()
    info = {
        "online": "ONLINE" in upper,
        "bot": "BOT" in upper,
        "eod": "EOD" in upper,
        "eof": "EOF" in upper,
        "write_protected": "WR_PROT" in upper,
        "no_media": "DR_OPEN" in upper or (bool(raw) and "NO MEDIUM" in upper),
        "file_number": None,
        "block_number": None,
        "block_size": None,
        "density": None,
        "raw": raw,
    }
    if m := re.search(r"file number\s*=\s*(-?\d+)", raw, re.I):
        info["file_number"] = int(m.group(1))
    if m := re.search(r"block number\s*=\s*(-?\d+)", raw, re.I):
        info["block_number"] = int(m.group(1))
    if m := re.search(r"block size\s+(\d+)\s+bytes", raw, re.I):
        info["block_size"] = int(m.group(1))
    if m := re.search(r"density code\s+0x([0-9a-f]+)", raw, re.I):
        info["density"] = f"0x{m.group(1).lower()}"
    return info


def parse_cdrom_info(text: str | None) -> dict[str, list[str]]:
    """Lê /proc/sys/dev/cdrom/info e devolve capacidades por nome (sr0 -> [...])."""
    if not text:
        return {}
    rows: dict[str, list[str]] = {}
    for line in text.splitlines():
        if ":" not in line:
            continue
        key, _, val = line.partition(":")
        rows[key.strip()] = val.strip().split()
    names = rows.get("drive name", [])
    cap_flags = [
        ("Can write CD-R", "CD-R"),
        ("Can write CD-RW", "CD-RW"),
        ("Can read DVD", "DVD"),
        ("Can write DVD-R", "DVD-R"),
        ("Can write DVD-RAM", "DVD-RAM"),
        ("Can write MRW", "MRW"),
    ]
    caps: dict[str, list[str]] = {n: [] for n in names}
    for field, label in cap_flags:
        vals = rows.get(field, [])
        for idx, name in enumerate(names):
            if idx < len(vals) and vals[idx] == "1":
                caps[name].append(label)
    return caps


def parse_udev_optical(text: str | None) -> dict:
    """Interpreta saída de `udevadm info --query=property --name=/dev/srX`."""
    props: dict[str, str] = {}
    for line in (text or "").splitlines():
        if "=" in line:
            k, _, v = line.partition("=")
            props[k.strip()] = v.strip()

    media_present = props.get("ID_CDROM_MEDIA") == "1"
    media_type = None
    for key, label in (
        ("ID_CDROM_MEDIA_BD_RE", "BD-RE"),
        ("ID_CDROM_MEDIA_BD_R", "BD-R"),
        ("ID_CDROM_MEDIA_BD", "BD-ROM"),
        ("ID_CDROM_MEDIA_DVD_PLUS_RW", "DVD+RW"),
        ("ID_CDROM_MEDIA_DVD_PLUS_R_DL", "DVD+R DL"),
        ("ID_CDROM_MEDIA_DVD_PLUS_R", "DVD+R"),
        ("ID_CDROM_MEDIA_DVD_RW", "DVD-RW"),
        ("ID_CDROM_MEDIA_DVD_R", "DVD-R"),
        ("ID_CDROM_MEDIA_DVD_RAM", "DVD-RAM"),
        ("ID_CDROM_MEDIA_DVD", "DVD-ROM"),
        ("ID_CDROM_MEDIA_CD_RW", "CD-RW"),
        ("ID_CDROM_MEDIA_CD_R", "CD-R"),
        ("ID_CDROM_MEDIA_CD", "CD-ROM"),
    ):
        if props.get(key) == "1":
            media_type = label
            break

    state = props.get("ID_CDROM_MEDIA_STATE") or ("complete" if media_present else "empty")
    if not media_present:
        state = "empty"

    return {
        "media_present": media_present,
        "media_type": media_type,
        "media_state": state,  # blank | appendable | complete | empty
        "label": props.get("ID_FS_LABEL") or None,
        "fstype": props.get("ID_FS_TYPE") or None,
        "sessions": int(props["ID_CDROM_MEDIA_SESSION_COUNT"]) if props.get("ID_CDROM_MEDIA_SESSION_COUNT", "").isdigit() else None,
        "writable": state in ("blank", "appendable") or (media_type or "").endswith(("RW", "RE", "RAM")),
    }


def parse_tar_listing(text: str, limit: int = 2000) -> list[dict]:
    entries: list[dict] = []
    for line in text.splitlines():
        if len(entries) >= limit:
            break
        m = TAR_LINE_RE.match(line.strip())
        if not m:
            continue
        mode, owner, size, mtime, name = m.groups()
        entries.append({
            "mode": mode,
            "owner": owner,
            "size": int(size),
            "mtime": mtime,
            "name": name,
            "is_dir": mode.startswith("d"),
        })
    return entries


# --------------------------------------------------------------------------
# Descoberta de hardware
# --------------------------------------------------------------------------
def _read_sys_text(path: Path) -> str:
    try:
        return path.read_text(encoding="utf-8", errors="replace").strip()
    except OSError:
        return ""


def list_lto_drives() -> list[dict]:
    sys_tape = Path("/sys/class/scsi_tape")
    if not sys_tape.is_dir():
        return []

    by_unit: dict[str, dict] = {}
    for entry in sorted(sys_tape.iterdir()):
        name = entry.name
        m = re.match(r"^(n?)st(\d+)$", name)
        if not m:
            continue
        is_non_rewind = m.group(1) == "n"
        unit = m.group(2)
        rec = by_unit.setdefault(unit, {"unit": unit, "non_rewind": None, "rewind": None, "sys": entry})
        if is_non_rewind:
            rec["non_rewind"] = f"/dev/{name}"
            rec["sys"] = entry
        else:
            rec["rewind"] = f"/dev/{name}"

    has_mt = shutil.which("mt") is not None
    drives: list[dict] = []
    for unit in sorted(by_unit, key=int):
        rec = by_unit[unit]
        dev = rec["non_rewind"] or rec["rewind"]
        if not dev:
            continue
        dev_dir = rec["sys"] / "device"
        vendor = _read_sys_text(dev_dir / "vendor")
        model = _read_sys_text(dev_dir / "model")
        rev = _read_sys_text(dev_dir / "rev")

        status = {"online": False, "no_media": True, "write_protected": False, "raw": ""}
        if has_mt:
            rc, out, err = _run(["mt", "-f", dev, "status"], timeout=4.0)
            status = parse_mt_status(out or err)
            if rc != 0 and not status["raw"]:
                status["raw"] = err.strip()

        drives.append({
            "id": f"st{unit}",
            "device": dev,
            "rewind_device": rec["rewind"] or dev,
            "vendor": vendor or None,
            "model": " ".join(filter(None, [vendor, model])) or f"Unidade LTO {unit}",
            "rev": rev or None,
            "status": status,
        })
    return drives


def list_optical_drives() -> list[dict]:
    rc, raw, _ = _run(
        ["lsblk", "-J", "-b", "-o", "NAME,KNAME,PATH,TYPE,SIZE,MODEL,VENDOR,SERIAL,FSTYPE,MOUNTPOINTS,RO,RM"],
        timeout=5.0,
    )
    if rc != 0 or not raw:
        return []
    try:
        devs = json.loads(raw).get("blockdevices", [])
    except ValueError:
        return []

    caps_map = parse_cdrom_info(_read_sys_text(Path("/proc/sys/dev/cdrom/info")))
    has_udev = shutil.which("udevadm") is not None

    drives: list[dict] = []
    for d in devs:
        kname = d.get("kname") or d.get("name") or ""
        if d.get("type") != "rom" and not re.match(r"^sr\d+$", kname):
            continue
        path = d.get("path") or f"/dev/{kname}"
        mounts = [m for m in (d.get("mountpoints") or []) if m]

        media = {
            "media_present": False,
            "media_type": None,
            "media_state": "empty",
            "label": None,
            "fstype": d.get("fstype"),
            "sessions": None,
            "writable": False,
        }
        if has_udev:
            urc, uout, _ = _run(["udevadm", "info", "--query=property", f"--name={path}"], timeout=4.0)
            if urc == 0:
                media = parse_udev_optical(uout)
                if not media["fstype"]:
                    media["fstype"] = d.get("fstype")

        try:
            size = int(d.get("size") or 0)
        except (TypeError, ValueError):
            size = 0
        if size > 0 and not media["media_present"]:
            media["media_present"] = True
            if media["media_state"] == "empty":
                media["media_state"] = "complete"

        vendor = (d.get("vendor") or "").strip()
        model = (d.get("model") or "").strip()
        drives.append({
            "id": kname,
            "device": path,
            "model": " ".join(filter(None, [vendor, model])) or f"Drive óptico {kname}",
            "serial": d.get("serial") or None,
            "size": size,
            "mountpoint": mounts[0] if mounts else None,
            "capabilities": caps_map.get(kname, []),
            "media": media,
        })
    return drives


def list_media_inventory() -> dict:
    fixture = os.environ.get("PANEL_MOCK_MEDIA")
    if fixture:
        try:
            data = json.loads(Path(fixture).read_text(encoding="utf-8"))
            return {
                "lto": data.get("lto", []),
                "optical": data.get("optical", []),
                "tools": available_tools(),
                "mock": True,
            }
        except (OSError, ValueError) as exc:
            return {"lto": [], "optical": [], "tools": available_tools(), "error": str(exc)}

    return {
        "lto": list_lto_drives(),
        "optical": list_optical_drives(),
        "tools": available_tools(),
        "mock": False,
    }


# --------------------------------------------------------------------------
# Controles síncronos rápidos (montar/ejetar/status)
# --------------------------------------------------------------------------
def optical_control(device: str, action: str) -> dict:
    dev = validate_optical_device(device)
    kname = Path(dev).name

    if action == "mount":
        for drv in list_optical_drives():
            if drv["device"] == dev and drv.get("mountpoint"):
                return {"ok": True, "mountpoint": drv["mountpoint"]}
        mp = MOUNT_ROOT / f"media-{kname}"
        mp.mkdir(parents=True, exist_ok=True)
        rc, _, err = _run(["mount", "-o", "ro", dev, str(mp)], timeout=15.0)
        if rc != 0:
            raise RuntimeError(err.strip() or f"Não foi possível montar {dev} (há um disco inserido?).")
        return {"ok": True, "mountpoint": str(mp)}

    if action == "umount":
        rc, _, err = _run(["umount", dev], timeout=15.0)
        if rc != 0:
            raise RuntimeError(err.strip() or f"Falha ao desmontar {dev}.")
        return {"ok": True}

    if action == "eject":
        _run(["umount", dev], timeout=10.0)
        cmd = ["eject", dev] if shutil.which("eject") else ["mt", "-f", dev, "eject"]
        rc, _, err = _run(cmd, timeout=15.0)
        if rc != 0:
            raise RuntimeError(err.strip() or f"Não foi possível ejetar {dev}.")
        return {"ok": True}

    if action == "close_tray":
        if not shutil.which("eject"):
            raise RuntimeError("Comando 'eject' não encontrado no servidor.")
        rc, _, err = _run(["eject", "-t", dev], timeout=15.0)
        if rc != 0:
            raise RuntimeError(err.strip() or f"Não foi possível fechar a bandeja de {dev}.")
        return {"ok": True}

    raise ValueError("Ação óptica inválida.")


def lto_quick_status(device: str) -> dict:
    dev = validate_lto_device(device)
    if not shutil.which("mt"):
        raise RuntimeError("Pacote 'mt-st' (comando mt) não instalado no servidor.")
    rc, out, err = _run(["mt", "-f", dev, "status"], timeout=10.0)
    status = parse_mt_status(out or err)
    if rc != 0 and not status["raw"]:
        raise RuntimeError(err.strip() or f"Falha ao consultar {dev}.")
    return {"device": dev, "status": status}


# --------------------------------------------------------------------------
# Fila de tarefas em segundo plano para LTO e CD/DVD
# --------------------------------------------------------------------------
def _sum_local_sources(sources: list[str]) -> tuple[list[Path], int, int]:
    paths: list[Path] = []
    total_bytes = 0
    total_files = 0
    for src in sources:
        p = Path(src).resolve()
        if not p.exists():
            raise FileNotFoundError(f"Caminho não encontrado: {src}")
        paths.append(p)
        if p.is_dir() and not p.is_symlink():
            for root, _, files in os.walk(p):
                for f in files:
                    fp = Path(root) / f
                    try:
                        total_bytes += fp.stat().st_size
                        total_files += 1
                    except OSError:
                        pass
        else:
            total_bytes += p.stat().st_size
            total_files += 1
    return paths, total_bytes, total_files


def _safe_volume_label(label: str) -> str:
    clean = re.sub(r"[^A-Za-z0-9_-]+", "_", (label or "").strip()).strip("_")
    return clean[:32] or "COBALTDECK"


def _optional_int(value: int | None, label: str, low: int, high: int) -> int | None:
    if value is None:
        return None
    if isinstance(value, bool):
        raise ValueError(f"{label} inválido.")
    try:
        number = int(value)
    except (TypeError, ValueError) as exc:
        raise ValueError(f"{label} inválido.") from exc
    if not low <= number <= high:
        raise ValueError(f"{label}: use um valor entre {low} e {high}.")
    return number


def _clean_tape_members(members: list[str] | None) -> list[str]:
    clean = []
    for raw in members or []:
        member = raw.strip()
        if (
            not member
            or member.startswith("/")
            or "\0" in member
            or ".." in PurePosixPath(member).parts
        ):
            raise ValueError(f"Caminho inválido dentro da fita: {raw!r}")
        clean.append(member)
    return clean


class MediaJobManager:
    """Executa operações de fita LTO e CD/DVD em threads de segundo plano."""

    def __init__(self, path: Path | None = None) -> None:
        self._path = path or (DATA_DIR / "media_jobs.json")
        self._lock = threading.Lock()
        self._dev_locks: dict[str, threading.Lock] = {}
        self._jobs: dict[str, dict] = {}
        self._cancels: dict[str, threading.Event] = {}
        self._procs: dict[str, subprocess.Popen] = {}
        self._pool = ThreadPoolExecutor(max_workers=2, thread_name_prefix="media")
        self._last_flush = 0.0
        self._load()

    def _device_lock(self, device: str) -> threading.Lock:
        with self._lock:
            return self._dev_locks.setdefault(device, threading.Lock())

    def _load(self) -> None:
        try:
            raw = json.loads(self._path.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            return
        if not isinstance(raw, list):
            return
        for job in raw[-60:]:
            if not isinstance(job, dict) or "id" not in job:
                continue
            if job.get("status") in ("queued", "running"):
                job["status"] = "error"
                job["error"] = "Interrompida pelo reinício do servidor."
                job["finished_at"] = time.time()
            self._jobs[job["id"]] = job

    def _save(self, force: bool = False) -> None:
        now = time.monotonic()
        if not force and (now - self._last_flush) < 1.0:
            return
        self._last_flush = now
        self._path.parent.mkdir(parents=True, exist_ok=True)
        items = list(self._jobs.values())[-60:]
        tmp = self._path.with_suffix(".tmp")
        try:
            tmp.write_text(json.dumps(items, indent=2), encoding="utf-8")
            os.replace(tmp, self._path)
        except OSError as exc:
            log.warning("Não foi possível salvar tarefas de mídia: %s", exc)

    def list_jobs(self) -> list[dict]:
        with self._lock:
            jobs = [dict(j) for j in self._jobs.values()]
        jobs.sort(key=lambda j: j.get("created_at", 0), reverse=True)
        return jobs[:30]

    def get_job(self, job_id: str) -> dict:
        with self._lock:
            job = self._jobs.get(job_id)
            if not job:
                raise FileNotFoundError("Tarefa não encontrada.")
            return dict(job)

    def clear_finished(self) -> dict:
        with self._lock:
            self._jobs = {k: v for k, v in self._jobs.items() if v["status"] in ("queued", "running")}
            self._save(force=True)
        return {"ok": True}

    def cancel(self, job_id: str) -> dict:
        proc: subprocess.Popen | None = None
        with self._lock:
            job = self._jobs.get(job_id)
            if not job:
                raise FileNotFoundError("Tarefa não encontrada.")
            ev = self._cancels.get(job_id)
            if ev:
                ev.set()
            proc = self._procs.get(job_id)
            if job["status"] == "queued":
                job["status"] = "cancelled"
                job["finished_at"] = time.time()
                self._save(force=True)
            out = dict(job)
        if proc and proc.poll() is None:
            try:
                proc.terminate()
            except OSError:
                pass
        return out

    def _submit(self, *, kind: str, device: str, label: str, user: str, params: dict) -> dict:
        job_id = uuid.uuid4().hex[:12]
        job = {
            "id": job_id,
            "kind": kind,
            "device": device,
            "label": label,
            "user": user,
            "params": params,
            "status": "queued",
            "progress": 0,
            "bytes_done": 0,
            "bytes_total": params.get("bytes_total", 0),
            "files_done": 0,
            "files_total": params.get("files_total", 0),
            "current_file": "",
            "speed_bps": 0,
            "logs": [],
            "entries": [],
            "created_at": time.time(),
            "started_at": None,
            "finished_at": None,
            "error": None,
        }
        ev = threading.Event()
        with self._lock:
            self._jobs[job_id] = job
            self._cancels[job_id] = ev
            self._save(force=True)
        self._pool.submit(self._run_job, job_id)
        return dict(job)

    # ---- Enfileiramento LTO ------------------------------------------------
    def enqueue_lto_control(self, *, device: str, action: str, user: str) -> dict:
        dev = validate_lto_device(device)
        allowed = {"rewind", "eod", "retension", "fsf", "bsf", "erase", "offline"}
        if action not in allowed:
            raise ValueError("Ação LTO inválida.")
        if not shutil.which("mt"):
            raise RuntimeError("Comando 'mt' não encontrado. Instale o pacote 'mt-st'.")
        labels = {
            "rewind": "Rebobinar fita",
            "eod": "Ir ao fim dos dados (EOD)",
            "retension": "Retensionar fita",
            "fsf": "Avançar 1 marca (FSF)",
            "bsf": "Voltar 1 marca (BSF)",
            "erase": "Apagar fita LTO",
            "offline": "Ejetar fita",
        }
        return self._submit(
            kind="lto_mt",
            device=dev,
            label=f"{labels[action]} ({dev})",
            user=user,
            params={"action": action},
        )

    def enqueue_lto_list(
        self, *, device: str, rewind_first: bool = True, block_factor: int | None = None, user: str,
    ) -> dict:
        dev = validate_lto_device(device)
        block_factor = _optional_int(block_factor, "Fator de bloco", 1, 4096)
        if not shutil.which("tar"):
            raise RuntimeError("Comando 'tar' não encontrado no servidor.")
        if rewind_first and not shutil.which("mt"):
            raise RuntimeError("Comando 'mt' não encontrado. Instale o pacote 'mt-st'.")
        return self._submit(
            kind="lto_list",
            device=dev,
            label=f"Ler índice da fita ({dev})",
            user=user,
            params={"rewind_first": rewind_first, "block_factor": block_factor},
        )

    def enqueue_lto_read(
        self,
        *,
        device: str,
        dst_dir: str,
        rewind_first: bool = True,
        members: list[str] | None = None,
        block_factor: int | None = None,
        user: str,
    ) -> dict:
        dev = validate_lto_device(device)
        block_factor = _optional_int(block_factor, "Fator de bloco", 1, 4096)
        dst = Path(dst_dir).resolve()
        if not dst.is_dir():
            raise ValueError("A pasta de destino precisa existir no servidor.")
        if not shutil.which("tar"):
            raise RuntimeError("Comando 'tar' não encontrado no servidor.")
        if rewind_first and not shutil.which("mt"):
            raise RuntimeError("Comando 'mt' não encontrado. Instale o pacote 'mt-st'.")
        clean_members = _clean_tape_members(members)
        return self._submit(
            kind="lto_read",
            device=dev,
            label=f"Ler LTO {dev} → {dst}",
            user=user,
            params={
                "dst_dir": str(dst),
                "rewind_first": rewind_first,
                "members": clean_members,
                "block_factor": block_factor,
            },
        )

    def enqueue_lto_write(
        self,
        *,
        device: str,
        sources: list[str],
        mode: str = "append",
        block_factor: int | None = None,
        user: str,
    ) -> dict:
        dev = validate_lto_device(device)
        block_factor = _optional_int(block_factor, "Fator de bloco", 1, 4096)
        if mode not in ("append", "overwrite"):
            raise ValueError("Modo inválido: use 'append' (anexar) ou 'overwrite' (sobrescrever do início).")
        if not sources:
            raise ValueError("Selecione ao menos um arquivo ou pasta para gravar na fita.")
        if not shutil.which("tar") or not shutil.which("mt"):
            raise RuntimeError("É necessário ter 'tar' e 'mt-st' instalados no servidor.")
        paths, total_bytes, total_files = _sum_local_sources(sources)
        return self._submit(
            kind="lto_write",
            device=dev,
            label=f"Gravar {len(paths)} item(ns) em {dev} ({'início' if mode == 'overwrite' else 'anexar'})",
            user=user,
            params={
                "sources": [str(p) for p in paths],
                "mode": mode,
                "block_factor": block_factor,
                "bytes_total": total_bytes,
                "files_total": total_files,
            },
        )

    # ---- Enfileiramento CD / DVD -------------------------------------------
    def enqueue_optical_read_iso(self, *, device: str, dst_dir: str, filename: str, user: str) -> dict:
        dev = validate_optical_device(device)
        dst = Path(dst_dir).resolve()
        if not dst.is_dir():
            raise ValueError("A pasta de destino precisa existir no servidor.")
        name = _validate_entry_name(filename or "disco.iso")
        if not name.lower().endswith(".iso"):
            name += ".iso"
        out_path = dst / name
        if out_path.exists():
            raise FileExistsError(f"Já existe '{name}' na pasta de destino.")
        return self._submit(
            kind="optical_read_iso",
            device=dev,
            label=f"Extrair ISO de {dev} → {name}",
            user=user,
            params={"dst_path": str(out_path)},
        )

    def enqueue_optical_write_iso(
        self, *, device: str, iso_path: str, speed: int | None = None, eject_after: bool = True, user: str,
    ) -> dict:
        dev = validate_optical_device(device)
        speed = _optional_int(speed, "Velocidade de gravação", 1, 64)
        iso = Path(iso_path).resolve()
        if not iso.is_file():
            raise FileNotFoundError("Arquivo .iso não encontrado.")
        if not any(shutil.which(t) for t in ("xorriso", "wodim", "growisofs")):
            raise RuntimeError("Nenhuma ferramenta de gravação encontrada. Instale 'xorriso' ou 'dvd+rw-tools'.")
        return self._submit(
            kind="optical_write_iso",
            device=dev,
            label=f"Gravar ISO {iso.name} em {dev}",
            user=user,
            params={
                "iso_path": str(iso),
                "speed": speed,
                "eject_after": eject_after,
                "bytes_total": iso.stat().st_size,
            },
        )

    def enqueue_optical_write_files(
        self,
        *,
        device: str,
        sources: list[str],
        volume_label: str = "COBALTDECK",
        multisession: bool = False,
        speed: int | None = None,
        eject_after: bool = True,
        user: str,
    ) -> dict:
        dev = validate_optical_device(device)
        speed = _optional_int(speed, "Velocidade de gravação", 1, 64)
        if not sources:
            raise ValueError("Selecione ao menos um arquivo ou pasta para gravar no disco.")
        has_xorriso = shutil.which("xorriso") is not None
        has_grow = shutil.which("growisofs") is not None
        has_gen_wodim = shutil.which("genisoimage") is not None and shutil.which("wodim") is not None
        if not (has_xorriso or has_grow or has_gen_wodim):
            raise RuntimeError("Instale 'xorriso' (recomendado) ou 'growisofs' para gravar arquivos em CD/DVD.")
        paths, total_bytes, total_files = _sum_local_sources(sources)
        label = _safe_volume_label(volume_label)
        return self._submit(
            kind="optical_write_files",
            device=dev,
            label=f"Gravar {len(paths)} item(ns) em {dev} [{label}]",
            user=user,
            params={
                "sources": [str(p) for p in paths],
                "volume_label": label,
                "multisession": multisession,
                "speed": speed,
                "eject_after": eject_after,
                "bytes_total": total_bytes,
                "files_total": total_files,
            },
        )

    def enqueue_optical_blank(self, *, device: str, mode: str = "fast", user: str) -> dict:
        dev = validate_optical_device(device)
        if mode not in ("fast", "all"):
            raise ValueError("Modo inválido: use 'fast' ou 'all'.")
        if not (shutil.which("xorriso") or shutil.which("wodim")):
            raise RuntimeError("Instale 'xorriso' ou 'wodim' para apagar mídia regravável.")
        return self._submit(
            kind="optical_blank",
            device=dev,
            label=f"Apagar mídia regravável ({dev}, {'rápido' if mode == 'fast' else 'completo'})",
            user=user,
            params={"mode": mode},
        )

    # ---- Execução interna --------------------------------------------------
    def _update(self, job_id: str, *, force: bool = False, **fields) -> None:
        with self._lock:
            job = self._jobs.get(job_id)
            if not job:
                return
            job.update(fields)
            self._save(force=force)

    def _append_log(self, job_id: str, line: str) -> None:
        clean = line.rstrip("\r\n")
        if not clean:
            return
        with self._lock:
            job = self._jobs.get(job_id)
            if not job:
                return
            logs = job.setdefault("logs", [])
            logs.append(clean[:300])
            if len(logs) > 60:
                del logs[:-60]
            self._save(force=False)

    def _run_subprocess(
        self,
        job_id: str,
        cmd: list[str],
        cancel: threading.Event,
        on_line=None,
    ) -> list[str]:
        proc = subprocess.Popen(
            cmd,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            errors="replace",
            bufsize=1,
        )
        with self._lock:
            self._procs[job_id] = proc
        lines: list[str] = []
        try:
            assert proc.stdout is not None
            for line in proc.stdout:
                if cancel.is_set():
                    proc.terminate()
                    raise CancelledError()
                lines.append(line.rstrip("\r\n"))
                self._append_log(job_id, line)
                if on_line:
                    on_line(line)
            rc = proc.wait()
            if cancel.is_set():
                raise CancelledError()
            if rc != 0:
                tail = "\n".join(lines[-5:]).strip()
                raise RuntimeError(tail or f"Comando saiu com código {rc}.")
            return lines
        finally:
            with self._lock:
                self._procs.pop(job_id, None)

    def _run_job(self, job_id: str) -> None:
        with self._lock:
            job = self._jobs.get(job_id)
            cancel = self._cancels.get(job_id)
            if not job or not cancel or cancel.is_set():
                return
            kind = job["kind"]
            device = job["device"]
            params = dict(job["params"])
            user = job["user"]

        lock = self._device_lock(device)
        with lock:
            if cancel.is_set():
                self._finish(job_id, "cancelled", error="Cancelada pelo usuário.")
                return
            self._update(job_id, force=True, status="running", started_at=time.time())
            try:
                if kind == "lto_mt":
                    self._exec_lto_mt(job_id, device, params, cancel)
                elif kind == "lto_list":
                    self._exec_lto_list(job_id, device, params, cancel)
                elif kind == "lto_read":
                    self._exec_lto_read(job_id, device, params, cancel)
                elif kind == "lto_write":
                    self._exec_lto_write(job_id, device, params, cancel)
                elif kind == "optical_read_iso":
                    self._exec_optical_read_iso(job_id, device, params, user, cancel)
                elif kind == "optical_write_iso":
                    self._exec_optical_write_iso(job_id, device, params, cancel)
                elif kind == "optical_write_files":
                    self._exec_optical_write_files(job_id, device, params, cancel)
                elif kind == "optical_blank":
                    self._exec_optical_blank(job_id, device, params, cancel)
                else:
                    raise RuntimeError(f"Tipo de tarefa desconhecido: {kind}")
                self._finish(job_id, "done", progress=100, current_file="")
            except CancelledError:
                self._finish(job_id, "cancelled", error="Cancelada pelo usuário.")
            except Exception as exc:  # noqa: BLE001
                log.exception("Erro na tarefa de mídia %s", job_id)
                self._finish(job_id, "error", error=str(exc))

    def _finish(self, job_id: str, status: str, **fields) -> None:
        with self._lock:
            job = self._jobs.get(job_id)
            if not job:
                return
            job.update(status=status, finished_at=time.time(), speed_bps=0, **fields)
            self._save(force=True)

    def _exec_lto_mt(self, job_id: str, device: str, params: dict, cancel: threading.Event) -> None:
        self._run_subprocess(job_id, ["mt", "-f", device, params["action"]], cancel)

    def _exec_lto_list(self, job_id: str, device: str, params: dict, cancel: threading.Event) -> None:
        if params.get("rewind_first", True):
            self._append_log(job_id, f"Rebobinando {device}…")
            self._run_subprocess(job_id, ["mt", "-f", device, "rewind"], cancel)
        cmd = ["tar", "-tvf", device]
        if params.get("block_factor"):
            cmd.extend(["-b", str(int(params["block_factor"]))])
        entries_count = 0

        def on_line(line: str) -> None:
            nonlocal entries_count
            if TAR_LINE_RE.match(line.strip()):
                entries_count += 1
                if entries_count % 25 == 0:
                    self._update(job_id, files_done=entries_count, current_file=line.strip()[:120])

        lines = self._run_subprocess(job_id, cmd, cancel, on_line=on_line)
        entries = parse_tar_listing("\n".join(lines))
        self._update(job_id, force=True, entries=entries, files_done=len(entries), files_total=len(entries))

    def _exec_lto_read(self, job_id: str, device: str, params: dict, cancel: threading.Event) -> None:
        if params.get("rewind_first", True):
            self._append_log(job_id, f"Rebobinando {device}…")
            self._run_subprocess(job_id, ["mt", "-f", device, "rewind"], cancel)
        cmd = [
            "tar", "-xvf", device, "-C", params["dst_dir"],
            "--no-same-owner", "--no-same-permissions", "--keep-old-files", "--keep-directory-symlink",
        ]
        if params.get("block_factor"):
            cmd.extend(["-b", str(int(params["block_factor"]))])
        members = params.get("members") or []
        if members:
            cmd.append("--")
            cmd.extend(members)
        files_done = 0

        def on_line(line: str) -> None:
            nonlocal files_done
            name = line.strip()
            if name:
                files_done += 1
                self._update(job_id, files_done=files_done, current_file=name)

        self._run_subprocess(job_id, cmd, cancel, on_line=on_line)

    def _exec_lto_write(self, job_id: str, device: str, params: dict, cancel: threading.Event) -> None:
        mt_op = "rewind" if params.get("mode") == "overwrite" else "eod"
        self._append_log(job_id, f"Posicionando fita ({mt_op})…")
        self._run_subprocess(job_id, ["mt", "-f", device, mt_op], cancel)

        cmd = ["tar", "-cvf", device]
        if params.get("block_factor"):
            cmd.extend(["-b", str(int(params["block_factor"]))])
        roots_by_name: dict[str, Path] = {}
        for src in params["sources"]:
            sp = Path(src)
            # `-C` é posicional no tar; prefixar nomes com hífen evita que sejam
            # interpretados como outra opção da linha de comando.
            arcname = f"./{sp.name}" if sp.name.startswith("-") else sp.name
            roots_by_name[sp.name] = sp.parent
            cmd.extend(["-C", str(sp.parent), arcname])

        bytes_done = 0
        files_done = 0
        total = params.get("bytes_total") or 0
        last_t = time.monotonic()
        last_b = 0

        def on_line(line: str) -> None:
            nonlocal bytes_done, files_done, last_t, last_b
            name = line.strip()
            if not name:
                return
            files_done += 1
            archived_name = name[2:] if name.startswith("./") else name
            head = archived_name.split("/", 1)[0]
            base = roots_by_name.get(head)
            if base:
                fp = base / archived_name.rstrip("/")
                try:
                    if fp.is_file():
                        bytes_done += fp.stat().st_size
                except OSError:
                    pass
            pct = min(99, round((bytes_done / total) * 100)) if total > 0 else 0
            now_m = time.monotonic()
            speed = 0
            if now_m - last_t >= 0.4:
                speed = round((bytes_done - last_b) / (now_m - last_t))
                last_t = now_m
                last_b = bytes_done
            self._update(
                job_id,
                files_done=files_done,
                bytes_done=bytes_done,
                progress=pct,
                speed_bps=speed,
                current_file=name,
            )

        self._run_subprocess(job_id, cmd, cancel, on_line=on_line)

    def _exec_optical_read_iso(
        self, job_id: str, device: str, params: dict, user: str, cancel: threading.Event,
    ) -> None:
        _run(["umount", device], timeout=8.0)
        dst = Path(params["dst_path"])
        total = 0
        rc, sz_out, _ = _run(["blockdev", "--getsize64", device], timeout=4.0)
        if rc == 0 and sz_out.strip().isdigit():
            total = int(sz_out.strip())
        self._update(job_id, force=True, bytes_total=total, current_file=dst.name)

        done = 0
        last_t = time.monotonic()
        last_b = 0
        chunk_size = 256 * 1024
        created = False
        try:
            # Exclusivo: não sobrescreve um ISO criado por outro processo entre o
            # enfileiramento e o início da tarefa.
            with open(device, "rb") as rfh, dst.open("xb") as wfh:
                created = True
                if total == 0:
                    try:
                        rfh.seek(0, os.SEEK_END)
                        total = rfh.tell()
                        rfh.seek(0)
                        if total:
                            self._update(job_id, force=True, bytes_total=total)
                    except OSError:
                        pass
                while True:
                    if cancel.is_set():
                        raise CancelledError()
                    buf = rfh.read(chunk_size)
                    if not buf:
                        break
                    wfh.write(buf)
                    done += len(buf)
                    now_m = time.monotonic()
                    if now_m - last_t >= 0.4:
                        speed = round((done - last_b) / (now_m - last_t))
                        pct = min(99, round((done / total) * 100)) if total > 0 else 0
                        last_t = now_m
                        last_b = done
                        self._update(job_id, bytes_done=done, progress=pct, speed_bps=speed)
        except Exception:
            if created:
                dst.unlink(missing_ok=True)
            raise
        _chown_to_user(dst, user)
        self._update(job_id, force=True, bytes_done=done, bytes_total=total or done)

    def _burn_progress_handler(self, job_id: str, total_bytes: int):
        def on_line(line: str) -> None:
            if m := PCT_RE.search(line):
                pct = min(99, round(float(m.group(1).replace(",", "."))))
                done = round(total_bytes * (pct / 100.0)) if total_bytes else 0
                self._update(job_id, progress=pct, bytes_done=done, current_file=line.strip()[:120])
        return on_line

    def _exec_optical_write_iso(self, job_id: str, device: str, params: dict, cancel: threading.Event) -> None:
        _run(["umount", device], timeout=8.0)
        iso = params["iso_path"]
        speed = params.get("speed")
        eject_after = params.get("eject_after", True)

        if shutil.which("xorriso"):
            cmd = ["xorriso", "-as", "cdrecord", "-v", f"dev={device}"]
            if speed:
                cmd.append(f"speed={int(speed)}")
            if eject_after:
                cmd.append("-eject")
            cmd.append(iso)
        elif shutil.which("wodim"):
            cmd = ["wodim", "-v", f"dev={device}"]
            if speed:
                cmd.append(f"speed={int(speed)}")
            if eject_after:
                cmd.append("-eject")
            cmd.append(iso)
        elif shutil.which("growisofs"):
            cmd = ["growisofs", "-dvd-compat", "-Z", f"{device}={iso}"]
            if speed:
                cmd.insert(1, f"-speed={int(speed)}")
        else:
            raise RuntimeError("Nenhuma ferramenta de gravação encontrada.")

        self._run_subprocess(
            job_id, cmd, cancel, on_line=self._burn_progress_handler(job_id, params.get("bytes_total", 0)),
        )

    def _exec_optical_write_files(self, job_id: str, device: str, params: dict, cancel: threading.Event) -> None:
        _run(["umount", device], timeout=8.0)
        sources = params["sources"]
        label = params["volume_label"]
        multisession = bool(params.get("multisession", False))
        speed = params.get("speed")
        eject_after = bool(params.get("eject_after", True))
        total_bytes = params.get("bytes_total", 0)

        if shutil.which("xorriso"):
            cmd = ["xorriso", "-dev", device]
            if not multisession:
                cmd.extend(["-blank", "as_needed"])
            cmd.extend(["-volid", label, "-rockridge", "on", "-joliet", "on"])
            cmd.extend(["-close", "off" if multisession else "on"])
            if speed:
                cmd.extend(["-speed", str(int(speed))])
            for src in sources:
                sp = Path(src)
                cmd.extend(["-map", str(sp), f"/{sp.name}"])
            cmd.append("-commit")
            if eject_after:
                cmd.extend(["-eject", "all"])
            self._run_subprocess(job_id, cmd, cancel, on_line=self._burn_progress_handler(job_id, total_bytes))
            return

        if shutil.which("growisofs"):
            flag = "-M" if multisession else "-Z"
            cmd = ["growisofs", flag, device, "-R", "-J", "-V", label, "-graft-points"]
            if speed:
                cmd.insert(1, f"-speed={int(speed)}")
            for src in sources:
                sp = Path(src)
                cmd.append(f"{sp.name}={sp}")
            self._run_subprocess(job_id, cmd, cancel, on_line=self._burn_progress_handler(job_id, total_bytes))
            if eject_after and shutil.which("eject"):
                _run(["eject", device], timeout=10.0)
            return

        fd, tmp = tempfile.mkstemp(prefix="painel-iso-", suffix=".iso")
        os.close(fd)
        iso_tmp = Path(tmp)
        try:
            mk_cmd = ["genisoimage", "-R", "-J", "-V", label, "-graft-points", "-o", str(iso_tmp)]
            for src in sources:
                sp = Path(src)
                mk_cmd.append(f"{sp.name}={sp}")
            self._append_log(job_id, "Gerando imagem ISO temporária…")
            self._run_subprocess(job_id, mk_cmd, cancel)
            burn_cmd = ["wodim", "-v", f"dev={device}"]
            if multisession:
                burn_cmd.append("-multi")
            if speed:
                burn_cmd.append(f"speed={int(speed)}")
            if eject_after:
                burn_cmd.append("-eject")
            burn_cmd.append(str(iso_tmp))
            self._run_subprocess(
                job_id, burn_cmd, cancel, on_line=self._burn_progress_handler(job_id, iso_tmp.stat().st_size),
            )
        finally:
            iso_tmp.unlink(missing_ok=True)

    def _exec_optical_blank(self, job_id: str, device: str, params: dict, cancel: threading.Event) -> None:
        _run(["umount", device], timeout=8.0)
        mode = params.get("mode", "fast")
        if shutil.which("xorriso"):
            cmd = ["xorriso", "-dev", device, "-blank", "fast" if mode == "fast" else "all"]
        else:
            cmd = ["wodim", "-v", f"dev={device}", f"blank={mode}"]
        self._run_subprocess(job_id, cmd, cancel, on_line=self._burn_progress_handler(job_id, 0))
