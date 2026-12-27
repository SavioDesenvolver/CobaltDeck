"""Gerenciador de arquivos unificado: sistema de arquivos local (e montagens SMB/RAID) + FTP remoto."""
from __future__ import annotations

import ftplib
import io
import mimetypes
import os
import posixpath
import re
import shutil
import stat
import subprocess
import tempfile
import time
from datetime import datetime
from pathlib import Path
from typing import Iterator

try:
    import grp
    import pwd
except ImportError:  # Windows (dev/testes)
    grp = None  # type: ignore[assignment]
    pwd = None  # type: ignore[assignment]

from .mounts import MountManager, is_ftp_path, join_ftp_uri, parse_ftp_uri

TEXT_EXTS = {
    ".txt", ".log", ".conf", ".cfg", ".ini", ".env", ".service", ".timer", ".socket",
    ".sh", ".bash", ".zsh", ".py", ".js", ".ts", ".jsx", ".tsx", ".css", ".html",
    ".htm", ".json", ".xml", ".yml", ".yaml", ".toml", ".md", ".sql", ".csv",
    ".gitignore", ".dockerignore", ".fstab", ".hosts",
}

VIEWABLE_MIME = (
    "text/",
    "image/",
    "video/",
    "audio/",
    "application/pdf",
    "application/json",
    "application/xml",
    "application/javascript",
)


def _is_viewable(mime: str) -> bool:
    return any(mime.startswith(prefix) for prefix in VIEWABLE_MIME)


def _validate_entry_name(name: str) -> str:
    clean = name.strip()
    if not clean or clean in (".", "..") or "/" in clean or "\\" in clean or "\0" in clean:
        raise ValueError("Nome inválido.")
    return clean


def _chown_to_user(p: Path, user: str) -> None:
    if pwd is None or not hasattr(os, "chown"):
        return
    try:
        pw = pwd.getpwnam(user)
        os.chown(p, pw.pw_uid, pw.pw_gid)
    except (KeyError, OSError):
        pass


def get_mime(path: str, probe_content: bool = True) -> str:
    name = Path(path).name
    ext = Path(name).suffix.lower()
    if ext in TEXT_EXTS:
        return "text/plain; charset=utf-8"
    mime, _ = mimetypes.guess_type(name)
    if mime:
        return mime
    if probe_content and not is_ftp_path(path):
        try:
            out = subprocess.run(["file", "--mime-type", "-b", path], capture_output=True, text=True, timeout=3)
            detected = out.stdout.strip()
            if detected:
                return detected
        except Exception:
            pass
    return "application/octet-stream"


# --------------------------------------------------------------------------
# Listagem e operações locais
# --------------------------------------------------------------------------
def _stat_entry(p: Path) -> dict:
    try:
        s = p.stat(follow_symlinks=False)
    except OSError:
        return {
            "name": p.name, "path": str(p), "is_dir": False, "is_link": False,
            "size": 0, "mtime": None, "mime": "", "viewable": False, "error": "sem permissão",
        }
    is_link = stat.S_ISLNK(s.st_mode)
    real: Path | None = None
    if is_link:
        try:
            real = p.resolve(strict=True)
        except OSError:
            pass
    is_dir = stat.S_ISDIR(s.st_mode) or bool(is_link and real and real.is_dir())
    mime = "" if is_dir else get_mime(str(p), probe_content=False)
    try:
        owner = pwd.getpwuid(s.st_uid).pw_name if pwd else str(s.st_uid)
    except KeyError:
        owner = str(s.st_uid)
    try:
        group = grp.getgrgid(s.st_gid).gr_name if grp else str(s.st_gid)
    except KeyError:
        group = str(s.st_gid)
    return {
        "name": p.name,
        "path": str(p),
        "is_dir": is_dir,
        "is_link": is_link,
        "link_target": str(os.readlink(p)) if is_link else None,
        "size": 0 if is_dir else s.st_size,
        "mtime": s.st_mtime,
        "mode": oct(stat.S_IMODE(s.st_mode)),
        "owner": owner,
        "group": group,
        "mime": mime,
        "viewable": _is_viewable(mime) if not is_dir else False,
    }


def list_dir(path: str, mounts: MountManager) -> dict:
    if is_ftp_path(path):
        return _ftp_list_dir(path, mounts)
    p = Path(path).resolve()
    try:
        raw = list(p.iterdir())
    except PermissionError:
        return {"error": "Sem permissão para listar este diretório.", "entries": []}
    except NotADirectoryError:
        return {"error": "Não é um diretório.", "entries": []}
    except FileNotFoundError:
        return {"error": "Diretório não encontrado.", "entries": []}
    except OSError as exc:
        return {"error": str(exc), "entries": []}

    items = [_stat_entry(e) for e in raw]
    items.sort(key=lambda x: (not x.get("is_dir", False), x["name"].lower()))
    parent = str(p.parent) if p != p.parent else None
    return {"path": str(p), "parent": parent, "remote": False, "entries": items}


def make_dir(path: str, name: str, user: str, mounts: MountManager) -> dict:
    try:
        clean = _validate_entry_name(name)
    except ValueError as exc:
        return {"error": str(exc)}
    if is_ftp_path(path):
        return _ftp_mkdir(path, clean, mounts)
    target = Path(path).resolve() / clean
    try:
        target.mkdir(mode=0o755)
        _chown_to_user(target, user)
        return {"ok": True, "path": str(target)}
    except FileExistsError:
        return {"error": "Já existe um item com esse nome."}
    except (PermissionError, OSError) as exc:
        return {"error": str(exc)}


def rename_entry(path: str, new_name: str, mounts: MountManager) -> dict:
    try:
        clean = _validate_entry_name(new_name)
    except ValueError as exc:
        return {"error": str(exc)}
    if is_ftp_path(path):
        return _ftp_rename(path, clean, mounts)
    p = Path(path).resolve()
    if p == p.parent:
        return {"error": "Não é possível renomear a raiz."}
    dest = p.parent / clean
    if dest.exists():
        return {"error": "Já existe um item com esse nome."}
    try:
        p.rename(dest)
        return {"ok": True, "path": str(dest)}
    except (PermissionError, OSError) as exc:
        return {"error": str(exc)}


def delete_entry(path: str, mounts: MountManager) -> dict:
    if is_ftp_path(path):
        return _ftp_delete(path, mounts)
    p = Path(path).resolve()
    if p == p.parent:
        return {"error": "Não é possível excluir a raiz."}
    try:
        if p.is_dir() and not p.is_symlink():
            shutil.rmtree(p)
        else:
            p.unlink()
        return {"ok": True}
    except (PermissionError, OSError) as exc:
        return {"error": str(exc)}


# --------------------------------------------------------------------------
# FTP remoto (via ftplib)
# --------------------------------------------------------------------------
_LIST_LINE_RE = re.compile(
    r"^([dl\-])([rwxstST\-]{9})\s+\d+\s+(\S+)\s+(\S+)\s+(\d+)\s+"
    r"([A-Za-z]{3}\s+\d{1,2}\s+(?:\d{2}:\d{2}|\d{4}))\s+(.+)$"
)


def _parse_ftp_mlsd_time(val: str) -> float | None:
    if not val:
        return None
    try:
        dt = datetime.strptime(val[:14], "%Y%m%d%H%M%S")
        return dt.timestamp()
    except ValueError:
        return None


def _ftp_list_dir(uri: str, mounts: MountManager) -> dict:
    mount_id, remote = parse_ftp_uri(uri)
    try:
        ftp = mounts.open_ftp(mount_id)
    except Exception as exc:
        return {"error": str(exc), "entries": []}
    try:
        entries: list[dict] = []
        try:
            for name, facts in ftp.mlsd(remote):
                if name in (".", ".."):
                    continue
                kind = (facts.get("type") or "").lower()
                is_dir = kind in ("dir", "cdir", "pdir")
                is_link = kind == "os.unix=symlink" or "symlink" in kind
                size = 0 if is_dir else int(facts.get("size") or 0)
                mtime = _parse_ftp_mlsd_time(facts.get("modify", ""))
                full = join_ftp_uri(mount_id, posixpath.join(remote, name))
                mime = "" if is_dir else get_mime(name, probe_content=False)
                entries.append({
                    "name": name, "path": full, "is_dir": is_dir, "is_link": is_link,
                    "size": size, "mtime": mtime, "owner": "", "group": "",
                    "mime": mime, "viewable": _is_viewable(mime) if not is_dir else False,
                })
        except ftplib.error_perm:
            lines: list[str] = []
            ftp.cwd(remote)
            ftp.retrlines("LIST", lines.append)
            for line in lines:
                m = _LIST_LINE_RE.match(line)
                if not m:
                    continue
                ftype, _, owner, group, size_s, _, name = m.groups()
                if " -> " in name and ftype == "l":
                    name = name.split(" -> ", 1)[0]
                if name in (".", ".."):
                    continue
                is_dir = ftype == "d"
                is_link = ftype == "l"
                full = join_ftp_uri(mount_id, posixpath.join(remote, name))
                mime = "" if is_dir else get_mime(name, probe_content=False)
                entries.append({
                    "name": name, "path": full, "is_dir": is_dir, "is_link": is_link,
                    "size": 0 if is_dir else int(size_s), "mtime": None,
                    "owner": owner, "group": group, "mime": mime,
                    "viewable": _is_viewable(mime) if not is_dir else False,
                })
        entries.sort(key=lambda x: (not x["is_dir"], x["name"].lower()))
        parent_remote = posixpath.dirname(remote.rstrip("/")) or "/"
        parent = join_ftp_uri(mount_id, parent_remote) if remote != "/" else None
        return {"path": join_ftp_uri(mount_id, remote), "parent": parent, "remote": True, "entries": entries}
    except Exception as exc:
        return {"error": str(exc), "entries": []}
    finally:
        try:
            ftp.quit()
        except Exception:
            ftp.close()


def _ftp_mkdir(uri: str, name: str, mounts: MountManager) -> dict:
    mount_id, remote = parse_ftp_uri(uri)
    target = posixpath.join(remote, name)
    ftp = mounts.open_ftp(mount_id)
    try:
        ftp.mkd(target)
        return {"ok": True, "path": join_ftp_uri(mount_id, target)}
    except Exception as exc:
        return {"error": str(exc)}
    finally:
        try:
            ftp.quit()
        except Exception:
            ftp.close()


def _ftp_rename(uri: str, new_name: str, mounts: MountManager) -> dict:
    mount_id, remote = parse_ftp_uri(uri)
    if remote == "/":
        return {"error": "Não é possível renomear a raiz."}
    dest = posixpath.join(posixpath.dirname(remote.rstrip("/")), new_name)
    ftp = mounts.open_ftp(mount_id)
    try:
        ftp.rename(remote, dest)
        return {"ok": True, "path": join_ftp_uri(mount_id, dest)}
    except Exception as exc:
        return {"error": str(exc)}
    finally:
        try:
            ftp.quit()
        except Exception:
            ftp.close()


def _ftp_delete(uri: str, mounts: MountManager) -> dict:
    mount_id, remote = parse_ftp_uri(uri)
    if remote == "/":
        return {"error": "Não é possível excluir a raiz."}
    ftp = mounts.open_ftp(mount_id)
    try:
        _ftp_rm_recursive(ftp, remote)
        return {"ok": True}
    except Exception as exc:
        return {"error": str(exc)}
    finally:
        try:
            ftp.quit()
        except Exception:
            ftp.close()


def _ftp_rm_recursive(ftp: ftplib.FTP, remote: str) -> None:
    try:
        ftp.delete(remote)
        return
    except ftplib.error_perm:
        pass
    # É diretório: remove filhos primeiro
    items: list[tuple[str, bool]] = []
    try:
        for name, facts in ftp.mlsd(remote):
            if name in (".", ".."):
                continue
            is_dir = (facts.get("type") or "").lower() in ("dir", "cdir", "pdir")
            items.append((name, is_dir))
    except ftplib.error_perm:
        lines: list[str] = []
        ftp.cwd(remote)
        ftp.retrlines("LIST", lines.append)
        for line in lines:
            m = _LIST_LINE_RE.match(line)
            if m and m.group(7) not in (".", ".."):
                items.append((m.group(7), m.group(1) == "d"))
    for name, is_dir in items:
        child = posixpath.join(remote, name)
        if is_dir:
            _ftp_rm_recursive(ftp, child)
        else:
            ftp.delete(child)
    ftp.rmd(remote)


def ftp_download_to_temp(uri: str, mounts: MountManager) -> tuple[Path, str, str]:
    """Baixa um arquivo FTP para um arquivo temporário para servir via FileResponse."""
    mount_id, remote = parse_ftp_uri(uri)
    name = posixpath.basename(remote) or "arquivo"
    mime = get_mime(name, probe_content=False)
    ftp = mounts.open_ftp(mount_id)
    try:
        fd, tmp_path = tempfile.mkstemp(prefix="painel-ftp-")
        try:
            with os.fdopen(fd, "wb") as fh:
                ftp.retrbinary(f"RETR {remote}", fh.write, blocksize=65536)
            return Path(tmp_path), name, mime
        except Exception:
            Path(tmp_path).unlink(missing_ok=True)
            raise
    finally:
        try:
            ftp.quit()
        except Exception:
            ftp.close()


def ftp_upload_file(dir_uri: str, filename: str, local_tmp: Path, mounts: MountManager) -> str:
    mount_id, remote_dir = parse_ftp_uri(dir_uri)
    remote_file = posixpath.join(remote_dir, filename)
    ftp = mounts.open_ftp(mount_id)
    try:
        with local_tmp.open("rb") as fh:
            ftp.storbinary(f"STOR {remote_file}", fh, blocksize=65536)
        return join_ftp_uri(mount_id, remote_file)
    finally:
        try:
            ftp.quit()
        except Exception:
            ftp.close()
