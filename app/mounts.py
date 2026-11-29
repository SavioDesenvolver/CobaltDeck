"""Montagens de rede (SMB/CIFS e FTP/FTPS).

- SMB monta em diretório real no sistema (/mnt/painel/<slug>) via mount.cifs.
- FTP/FTPS conecta nativamente via ftplib (sem depender de FUSE) e expõe
  caminhos virtuais `ftp://<id>/...` integrados ao gerenciador e às transferências.
"""
from __future__ import annotations

import ftplib
import json
import logging
import os
import re
import shutil
import subprocess
import tempfile
import threading
from pathlib import Path

from .config import DATA_DIR

log = logging.getLogger("painel.mounts")

MOUNT_ROOT = Path(os.environ.get("PANEL_MOUNT_ROOT", "/mnt/painel"))
NET_FS_TYPES = {"cifs", "smb3", "nfs", "nfs4", "fuse.sshfs", "fuse.rclone", "fuse.curlftpfs"}
SLUG_RE = re.compile(r"[^a-z0-9_-]+")


def _slugify(text: str) -> str:
    slug = SLUG_RE.sub("-", text.strip().lower()).strip("-")
    return slug[:40] or "rede"


def _unescape_proc_mount(text: str) -> str:
    return (
        text.replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
    )


def read_proc_mounts() -> list[dict]:
    """Lê montagens de rede ativas em /proc/mounts."""
    try:
        lines = Path("/proc/mounts").read_text(encoding="utf-8", errors="replace").splitlines()
    except OSError:
        return []
    out: list[dict] = []
    for line in lines:
        parts = line.split()
        if len(parts) < 3:
            continue
        source, target, fstype = _unescape_proc_mount(parts[0]), _unescape_proc_mount(parts[1]), parts[2]
        if fstype in NET_FS_TYPES:
            out.append({"source": source, "mountpoint": target, "fstype": fstype})
    return out


def is_ftp_path(path: str) -> bool:
    return path.startswith("ftp://")


def parse_ftp_uri(uri: str) -> tuple[str, str]:
    """Divide 'ftp://<mount_id>/sub/dir' em (mount_id, '/sub/dir')."""
    if not uri.startswith("ftp://"):
        raise ValueError("Caminho FTP inválido")
    rest = uri[6:]
    mount_id, _, rel = rest.partition("/")
    if not mount_id:
        raise ValueError("Identificador do servidor FTP ausente")
    norm = "/" + "/".join(p for p in rel.split("/") if p and p != ".")
    return mount_id, norm


def join_ftp_uri(mount_id: str, remote_path: str) -> str:
    clean = "/" + "/".join(p for p in remote_path.split("/") if p and p != ".")
    return f"ftp://{mount_id}{clean}"


class MountManager:
    """Gerencia compartilhamentos SMB e conexões FTP persistentes."""

    def __init__(self, path: Path | None = None, mount_root: Path | None = None) -> None:
        self._path = path or (DATA_DIR / "mounts.json")
        self._mount_root = mount_root or MOUNT_ROOT
        self._lock = threading.Lock()
        self._items: dict[str, dict] = {}
        self._load()

    def _load(self) -> None:
        try:
            raw = json.loads(self._path.read_text(encoding="utf-8"))
            if isinstance(raw, dict):
                self._items = {k: v for k, v in raw.items() if isinstance(k, str) and isinstance(v, dict)}
        except (OSError, ValueError):
            self._items = {}

    def _save(self) -> None:
        self._path.parent.mkdir(parents=True, exist_ok=True)
        tmp = self._path.with_suffix(".tmp")
        fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        try:
            with os.fdopen(fd, "w", encoding="utf-8") as fh:
                json.dump(self._items, fh, indent=2)
        except Exception:
            tmp.unlink(missing_ok=True)
            raise
        os.replace(tmp, self._path)

    def _public_view(self, item: dict, active_mps: set[str]) -> dict:
        kind = item["kind"]
        if kind == "smb":
            mp = item["mountpoint"]
            return {
                "id": item["id"],
                "kind": "smb",
                "name": item["name"],
                "host": item["host"],
                "share": item["share"],
                "username": item.get("username") or "",
                "path": mp,
                "mounted": mp in active_mps,
                "source": f"//{item['host']}/{item['share']}",
            }
        return {
            "id": item["id"],
            "kind": "ftp",
            "name": item["name"],
            "host": item["host"],
            "port": item.get("port", 21),
            "username": item.get("username") or "anonymous",
            "tls": bool(item.get("tls")),
            "path": join_ftp_uri(item["id"], item.get("base_path") or "/"),
            "mounted": True,
            "source": f"{'ftps' if item.get('tls') else 'ftp'}://{item['host']}:{item.get('port', 21)}",
        }

    def list_mounts(self) -> list[dict]:
        proc = read_proc_mounts()
        active_mps = {m["mountpoint"] for m in proc}
        with self._lock:
            items = [self._public_view(item, active_mps) for item in self._items.values()]
        known_mps = {i["path"] for i in items if i["kind"] == "smb"}
        for m in proc:
            if m["mountpoint"] not in known_mps:
                items.append({
                    "id": f"sys:{m['mountpoint']}",
                    "kind": m["fstype"],
                    "name": Path(m["mountpoint"]).name or m["mountpoint"],
                    "host": m["source"],
                    "path": m["mountpoint"],
                    "mounted": True,
                    "external": True,
                    "source": m["source"],
                })
        return items

    def get_ftp_config(self, mount_id: str) -> dict:
        with self._lock:
            item = self._items.get(mount_id)
            if not item or item.get("kind") != "ftp":
                raise FileNotFoundError(f"Servidor FTP '{mount_id}' não encontrado.")
            return dict(item)

    def open_ftp(self, mount_id: str) -> ftplib.FTP:
        cfg = self.get_ftp_config(mount_id)
        return _connect_ftp(cfg)

    def add_smb(
        self,
        *,
        name: str,
        host: str,
        share: str,
        username: str = "",
        password: str = "",
        domain: str = "",
        port: int = 445,
    ) -> dict:
        host = host.strip().lstrip("/")
        share = share.strip().strip("/")
        name = name.strip() or f"{host}/{share}"
        if not host or not share:
            raise ValueError("Informe o servidor (host/IP) e o compartilhamento.")
        if any(c in host + share for c in ("\n", "\r", "\0", "..")):
            raise ValueError("Servidor ou compartilhamento inválido.")

        base_id = f"smb-{_slugify(name)}"
        with self._lock:
            mount_id = base_id
            idx = 2
            while mount_id in self._items:
                mount_id = f"{base_id}-{idx}"
                idx += 1
            mountpoint = str(self._mount_root / _slugify(mount_id))

        _mount_cifs(
            host=host,
            share=share,
            mountpoint=Path(mountpoint),
            username=username,
            password=password,
            domain=domain,
            port=port,
        )

        record = {
            "id": mount_id,
            "kind": "smb",
            "name": name,
            "host": host,
            "share": share,
            "username": username,
            "password": password,
            "domain": domain,
            "port": port,
            "mountpoint": mountpoint,
        }
        with self._lock:
            self._items[mount_id] = record
            self._save()
        return self._public_view(record, {mountpoint})

    def remount_smb(self, mount_id: str) -> dict:
        with self._lock:
            item = self._items.get(mount_id)
            if not item or item.get("kind") != "smb":
                raise FileNotFoundError("Compartilhamento SMB não encontrado.")
            cfg = dict(item)
        _mount_cifs(
            host=cfg["host"],
            share=cfg["share"],
            mountpoint=Path(cfg["mountpoint"]),
            username=cfg.get("username", ""),
            password=cfg.get("password", ""),
            domain=cfg.get("domain", ""),
            port=int(cfg.get("port", 445)),
        )
        return self._public_view(cfg, {cfg["mountpoint"]})

    def add_ftp(
        self,
        *,
        name: str,
        host: str,
        port: int = 21,
        username: str = "anonymous",
        password: str = "",
        tls: bool = False,
        base_path: str = "/",
    ) -> dict:
        host = host.strip()
        name = name.strip() or host
        if not host:
            raise ValueError("Informe o endereço (host/IP) do servidor FTP.")
        if not (1 <= int(port) <= 65535):
            raise ValueError("Porta FTP inválida.")
        base_path = "/" + "/".join(p for p in (base_path or "/").split("/") if p and p != ".")

        base_id = f"ftp-{_slugify(name)}"
        with self._lock:
            mount_id = base_id
            idx = 2
            while mount_id in self._items:
                mount_id = f"{base_id}-{idx}"
                idx += 1

        record = {
            "id": mount_id,
            "kind": "ftp",
            "name": name,
            "host": host,
            "port": int(port),
            "username": username.strip() or "anonymous",
            "password": password,
            "tls": bool(tls),
            "base_path": base_path,
        }
        # Testa a conexão antes de salvar
        ftp = _connect_ftp(record)
        try:
            ftp.cwd(base_path)
        finally:
            try:
                ftp.quit()
            except Exception:
                ftp.close()

        with self._lock:
            self._items[mount_id] = record
            self._save()
        return self._public_view(record, set())

    def remove_mount(self, mount_id: str) -> dict:
        with self._lock:
            item = self._items.get(mount_id)
        if not item:
            raise FileNotFoundError("Montagem não encontrada.")
        if item["kind"] == "smb":
            mp = Path(item["mountpoint"])
            active = {m["mountpoint"] for m in read_proc_mounts()}
            if str(mp) in active:
                res = subprocess.run(["umount", str(mp)], capture_output=True, text=True, timeout=15)
                if res.returncode != 0:
                    raise RuntimeError(res.stderr.strip() or "Não foi possível desmontar (pasta em uso).")
            try:
                if mp.is_dir() and not any(mp.iterdir()):
                    mp.rmdir()
            except OSError:
                pass
        with self._lock:
            self._items.pop(mount_id, None)
            self._save()
        return {"ok": True}


def _connect_ftp(cfg: dict) -> ftplib.FTP:
    host = cfg["host"]
    port = int(cfg.get("port", 21))
    user = cfg.get("username") or "anonymous"
    password = cfg.get("password") or ""
    tls = bool(cfg.get("tls"))
    ftp: ftplib.FTP = ftplib.FTP_TLS() if tls else ftplib.FTP()
    try:
        ftp.connect(host, port, timeout=15)
        ftp.login(user, password)
        if tls and isinstance(ftp, ftplib.FTP_TLS):
            ftp.prot_p()
        ftp.encoding = "utf-8"
        return ftp
    except Exception as exc:
        try:
            ftp.close()
        except Exception:
            pass
        raise RuntimeError(f"Falha ao conectar no FTP {host}:{port}: {exc}") from exc


def _mount_cifs(
    *,
    host: str,
    share: str,
    mountpoint: Path,
    username: str,
    password: str,
    domain: str,
    port: int,
) -> None:
    if not shutil.which("mount.cifs"):
        raise RuntimeError("O utilitário mount.cifs não está instalado. Execute: apt install cifs-utils")

    mountpoint.mkdir(parents=True, exist_ok=True)
    opts = ["rw", "iocharset=utf8", "file_mode=0664", "dir_mode=0775"]
    if port and int(port) != 445:
        opts.append(f"port={int(port)}")

    cred_path: str | None = None
    try:
        if username:
            fd, cred_path = tempfile.mkstemp(prefix="painel-smb-", text=True)
            os.chmod(cred_path, 0o600)
            with os.fdopen(fd, "w", encoding="utf-8") as fh:
                fh.write(f"username={username}\n")
                fh.write(f"password={password}\n")
                if domain:
                    fh.write(f"domain={domain}\n")
            opts.append(f"credentials={cred_path}")
        else:
            opts.append("guest")

        cmd = ["mount", "-t", "cifs", f"//{host}/{share}", str(mountpoint), "-o", ",".join(opts)]
        res = subprocess.run(cmd, capture_output=True, text=True, timeout=20)
        if res.returncode != 0:
            err = res.stderr.strip() or res.stdout.strip() or f"código {res.returncode}"
            raise RuntimeError(f"Erro ao montar //{host}/{share}: {err}")
    finally:
        if cred_path:
            try:
                os.unlink(cred_path)
            except OSError:
                pass
