"""Gerenciador de transferências em segundo plano no servidor.

Executa cópias e movimentações (local <-> local, local <-> SMB, local <-> FTP,
FTP <-> FTP) em threads daemon no servidor. As transferências continuam mesmo
se o usuário fechar o navegador ou desligar o computador cliente.
"""
from __future__ import annotations

import ftplib
import json
import logging
import os
import posixpath
import shutil
import threading
import time
import uuid
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from .files import _ftp_rm_recursive, _validate_entry_name
from .mounts import MountManager, is_ftp_path, join_ftp_uri, parse_ftp_uri

log = logging.getLogger("painel.transfers")

CHUNK_SIZE = 256 * 1024  # 256 KiB


class CancelledError(Exception):
    pass


def _basename(path: str) -> str:
    if is_ftp_path(path):
        _, remote = parse_ftp_uri(path)
        return posixpath.basename(remote.rstrip("/")) or "raiz"
    return Path(path).name or "raiz"


def _join(base: str, name: str) -> str:
    if is_ftp_path(base):
        mount_id, remote = parse_ftp_uri(base)
        return join_ftp_uri(mount_id, posixpath.join(remote, name))
    return str(Path(base) / name)


class TransferManager:
    def __init__(self, mounts: MountManager, path: Path | None = None) -> None:
        from .config import DATA_DIR
        self._mounts = mounts
        self._path = path or (DATA_DIR / "transfers.json")
        self._lock = threading.Lock()
        self._jobs: dict[str, dict] = {}
        self._cancels: dict[str, threading.Event] = {}
        self._pool = ThreadPoolExecutor(max_workers=2, thread_name_prefix="xfer")
        self._last_flush = 0.0
        self._load()

    def _load(self) -> None:
        try:
            raw = json.loads(self._path.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            return
        if not isinstance(raw, list):
            return
        for job in raw[-100:]:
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
        items = list(self._jobs.values())[-100:]
        tmp = self._path.with_suffix(".tmp")
        try:
            tmp.write_text(json.dumps(items, indent=2), encoding="utf-8")
            os.replace(tmp, self._path)
        except OSError as exc:
            log.warning("Não foi possível salvar transferências: %s", exc)

    def list_jobs(self) -> list[dict]:
        with self._lock:
            jobs = [dict(j) for j in self._jobs.values()]
        jobs.sort(key=lambda j: j.get("created_at", 0), reverse=True)
        return jobs[:50]

    def enqueue(self, *, op: str, sources: list[str], dst_dir: str, user: str) -> dict:
        if op not in ("copy", "move"):
            raise ValueError("Operação inválida: use 'copy' ou 'move'.")
        if not sources:
            raise ValueError("Nenhum item de origem informado.")
        if not is_ftp_path(dst_dir):
            dst_p = Path(dst_dir).resolve()
            if not dst_p.is_dir():
                raise ValueError("O destino precisa ser uma pasta existente.")
            dst_dir = str(dst_p)
        if op == "move":
            for src in sources:
                if _join(dst_dir, _basename(src)) == (src if is_ftp_path(src) else str(Path(src).resolve())):
                    raise ValueError("A origem e o destino são os mesmos.")

        job_id = uuid.uuid4().hex[:12]
        now = time.time()
        label = _basename(sources[0]) if len(sources) == 1 else f"{len(sources)} itens"
        job = {
            "id": job_id,
            "op": op,
            "label": label,
            "sources": list(sources),
            "dst_dir": dst_dir,
            "user": user,
            "status": "queued",
            "bytes_done": 0,
            "bytes_total": 0,
            "files_done": 0,
            "files_total": 0,
            "current_file": "",
            "speed_bps": 0,
            "created_at": now,
            "started_at": None,
            "finished_at": None,
            "error": None,
        }
        cancel_ev = threading.Event()
        with self._lock:
            self._jobs[job_id] = job
            self._cancels[job_id] = cancel_ev
            self._save(force=True)
        self._pool.submit(self._run_job, job_id)
        return dict(job)

    def cancel(self, job_id: str) -> dict:
        with self._lock:
            job = self._jobs.get(job_id)
            if not job:
                raise FileNotFoundError("Transferência não encontrada.")
            ev = self._cancels.get(job_id)
            if ev:
                ev.set()
            if job["status"] == "queued":
                job["status"] = "cancelled"
                job["finished_at"] = time.time()
                self._save(force=True)
            return dict(job)

    def clear_finished(self) -> dict:
        with self._lock:
            keep = {k: v for k, v in self._jobs.items() if v["status"] in ("queued", "running")}
            self._jobs = keep
            self._save(force=True)
        return {"ok": True}

    def _update(self, job_id: str, **fields) -> None:
        with self._lock:
            job = self._jobs.get(job_id)
            if not job:
                return
            job.update(fields)
            self._save(force=False)

    def _run_job(self, job_id: str) -> None:
        with self._lock:
            job = self._jobs.get(job_id)
            cancel = self._cancels.get(job_id)
            if not job or not cancel or cancel.is_set():
                return
            sources = list(job["sources"])
            dst_dir = job["dst_dir"]
            op = job["op"]

        started = time.time()
        self._update(job_id, status="running", started_at=started)
        try:
            # 1. Atalho instantâneo: mover no mesmo sistema de arquivos local
            if op == "move" and not is_ftp_path(dst_dir) and all(not is_ftp_path(s) for s in sources):
                if self._try_instant_move(job_id, sources, dst_dir, cancel):
                    self._finish(job_id, "done")
                    return

            # 2. Planeja todos os arquivos (suporta pastas recursivas, local e FTP)
            plan, total_bytes = self._build_plan(sources, dst_dir, cancel)
            self._update(job_id, files_total=len(plan), bytes_total=total_bytes)

            bytes_done = 0
            files_done = 0
            last_t = time.monotonic()
            last_b = 0
            speed = 0

            def on_chunk(n: int) -> None:
                nonlocal bytes_done, last_t, last_b, speed
                if cancel.is_set():
                    raise CancelledError()
                bytes_done += n
                now_m = time.monotonic()
                dt = now_m - last_t
                if dt >= 0.4:
                    speed = round((bytes_done - last_b) / dt)
                    last_t = now_m
                    last_b = bytes_done
                    self._update(job_id, bytes_done=bytes_done, speed_bps=speed)

            for item in plan:
                if cancel.is_set():
                    raise CancelledError()
                self._update(job_id, current_file=item["name"])
                if item["kind"] == "dir":
                    self._ensure_dir(item["dst"])
                else:
                    self._transfer_file(item["src"], item["dst"], on_chunk)
                files_done += 1
                self._update(job_id, files_done=files_done, bytes_done=bytes_done, speed_bps=speed)

            if op == "move":
                for src in sources:
                    if cancel.is_set():
                        raise CancelledError()
                    self._remove_source(src)

            self._finish(job_id, "done", bytes_done=bytes_done, files_done=files_done, current_file="")
        except CancelledError:
            self._finish(job_id, "cancelled", error="Cancelada pelo usuário.")
        except Exception as exc:  # noqa: BLE001
            log.exception("Erro na transferência %s", job_id)
            self._finish(job_id, "error", error=str(exc))

    def _finish(self, job_id: str, status: str, **fields) -> None:
        with self._lock:
            job = self._jobs.get(job_id)
            if not job:
                return
            job.update(status=status, finished_at=time.time(), speed_bps=0, **fields)
            self._save(force=True)

    def _try_instant_move(self, job_id: str, sources: list[str], dst_dir: str, cancel: threading.Event) -> bool:
        dst_p = Path(dst_dir).resolve()
        dst_dev = os.stat(dst_p).st_dev
        for src in sources:
            sp = Path(src).resolve()
            if not sp.exists():
                raise FileNotFoundError(f"Origem não encontrada: {src}")
            if os.stat(sp).st_dev != dst_dev:
                return False
            if sp == dst_p or sp in dst_p.parents:
                raise ValueError("Não é possível mover uma pasta para dentro dela mesma.")
        for i, src in enumerate(sources, 1):
            if cancel.is_set():
                raise CancelledError()
            sp = Path(src).resolve()
            target = dst_p / sp.name
            if target.exists():
                raise FileExistsError(f"Já existe '{sp.name}' no destino.")
            self._update(job_id, current_file=sp.name, files_total=len(sources), files_done=i - 1)
            os.rename(sp, target)
            self._update(job_id, files_done=i)
        return True

    def _build_plan(self, sources: list[str], dst_dir: str, cancel: threading.Event) -> tuple[list[dict], int]:
        plan: list[dict] = []
        total_bytes = 0
        for src in sources:
            if cancel.is_set():
                raise CancelledError()
            name = _validate_entry_name(_basename(src))
            target = _join(dst_dir, name)
            if not is_ftp_path(src):
                sp = Path(src).resolve()
                if not sp.exists():
                    raise FileNotFoundError(f"Origem não encontrada: {src}")
                if not is_ftp_path(dst_dir):
                    dp = Path(dst_dir).resolve()
                    if sp == dp or sp in dp.parents:
                        raise ValueError("Não é possível copiar/mover uma pasta para dentro dela mesma.")
                if sp.is_dir() and not sp.is_symlink():
                    plan.append({"kind": "dir", "dst": target, "name": sp.name})
                    for root, dirs, files in os.walk(sp):
                        rel_root = Path(root).relative_to(sp)
                        cur_dst = target if str(rel_root) == "." else _join(target, rel_root.as_posix())
                        for d in sorted(dirs):
                            plan.append({"kind": "dir", "dst": _join(cur_dst, d), "name": d})
                        for f in sorted(files):
                            fp = Path(root) / f
                            sz = fp.stat().st_size if fp.exists() else 0
                            total_bytes += sz
                            plan.append({"kind": "file", "src": str(fp), "dst": _join(cur_dst, f), "name": f})
                else:
                    sz = sp.stat().st_size
                    total_bytes += sz
                    plan.append({"kind": "file", "src": str(sp), "dst": target, "name": sp.name})
            else:
                mount_id, remote = parse_ftp_uri(src)
                ftp = self._mounts.open_ftp(mount_id)
                try:
                    t_bytes = self._walk_ftp(ftp, mount_id, remote, target, plan, cancel)
                    total_bytes += t_bytes
                finally:
                    try:
                        ftp.quit()
                    except Exception:
                        ftp.close()
        return plan, total_bytes

    def _walk_ftp(
        self,
        ftp: ftplib.FTP,
        mount_id: str,
        remote: str,
        dst: str,
        plan: list[dict],
        cancel: threading.Event,
    ) -> int:
        if cancel.is_set():
            raise CancelledError()
        # Tenta saber se é diretório via cwd
        is_dir = False
        cur = ftp.pwd()
        try:
            ftp.cwd(remote)
            is_dir = True
        except ftplib.error_perm:
            is_dir = False
        finally:
            try:
                ftp.cwd(cur)
            except Exception:
                pass

        name = posixpath.basename(remote.rstrip("/")) or "raiz"
        if not is_dir:
            try:
                sz = ftp.size(remote) or 0
            except Exception:
                sz = 0
            plan.append({"kind": "file", "src": join_ftp_uri(mount_id, remote), "dst": dst, "name": name})
            return sz

        plan.append({"kind": "dir", "dst": dst, "name": name})
        total = 0
        children: list[tuple[str, bool, int]] = []
        try:
            for cname, facts in ftp.mlsd(remote):
                if cname in (".", ".."):
                    continue
                cdir = (facts.get("type") or "").lower() in ("dir", "cdir", "pdir")
                csz = 0 if cdir else int(facts.get("size") or 0)
                children.append((cname, cdir, csz))
        except ftplib.error_perm:
            from .files import _LIST_LINE_RE
            lines: list[str] = []
            ftp.cwd(remote)
            ftp.retrlines("LIST", lines.append)
            for line in lines:
                m = _LIST_LINE_RE.match(line)
                if m and m.group(7) not in (".", ".."):
                    cdir = m.group(1) == "d"
                    csz = 0 if cdir else int(m.group(5))
                    children.append((m.group(7), cdir, csz))
        for cname, cdir, csz in children:
            c_remote = posixpath.join(remote, cname)
            c_dst = _join(dst, cname)
            if cdir:
                total += self._walk_ftp(ftp, mount_id, c_remote, c_dst, plan, cancel)
            else:
                total += csz
                plan.append({"kind": "file", "src": join_ftp_uri(mount_id, c_remote), "dst": c_dst, "name": cname})
        return total

    def _ensure_dir(self, dst: str) -> None:
        if not is_ftp_path(dst):
            Path(dst).mkdir(parents=True, exist_ok=True)
            return
        mount_id, remote = parse_ftp_uri(dst)
        ftp = self._mounts.open_ftp(mount_id)
        try:
            parts = [p for p in remote.split("/") if p]
            cur = ""
            for p in parts:
                cur += f"/{p}"
                try:
                    ftp.mkd(cur)
                except ftplib.error_perm:
                    pass
        finally:
            try:
                ftp.quit()
            except Exception:
                ftp.close()

    def _transfer_file(self, src: str, dst: str, on_chunk) -> None:
        src_ftp = is_ftp_path(src)
        dst_ftp = is_ftp_path(dst)

        if not src_ftp and not dst_ftp:
            sp, dp = Path(src), Path(dst)
            dp.parent.mkdir(parents=True, exist_ok=True)
            with sp.open("rb") as rfh, dp.open("wb") as wfh:
                while True:
                    buf = rfh.read(CHUNK_SIZE)
                    if not buf:
                        break
                    wfh.write(buf)
                    on_chunk(len(buf))
            try:
                shutil.copystat(sp, dp)
            except OSError:
                pass
            return

        if not src_ftp and dst_ftp:
            mount_id, remote = parse_ftp_uri(dst)
            ftp = self._mounts.open_ftp(mount_id)
            try:
                with Path(src).open("rb") as rfh:
                    ftp.storbinary(
                        f"STOR {remote}",
                        _ProgressReader(rfh, on_chunk),
                        blocksize=CHUNK_SIZE,
                    )
            finally:
                try:
                    ftp.quit()
                except Exception:
                    ftp.close()
            return

        if src_ftp and not dst_ftp:
            mount_id, remote = parse_ftp_uri(src)
            dp = Path(dst)
            dp.parent.mkdir(parents=True, exist_ok=True)
            ftp = self._mounts.open_ftp(mount_id)
            try:
                with dp.open("wb") as wfh:
                    def _write(chunk: bytes) -> None:
                        wfh.write(chunk)
                        on_chunk(len(chunk))
                    ftp.retrbinary(f"RETR {remote}", _write, blocksize=CHUNK_SIZE)
            finally:
                try:
                    ftp.quit()
                except Exception:
                    ftp.close()
            return

        # FTP <-> FTP: baixa para temp local em chunks e envia
        import tempfile
        fd, tmp = tempfile.mkstemp(prefix="painel-xfer-")
        os.close(fd)
        tmp_p = Path(tmp)
        try:
            self._transfer_file(src, str(tmp_p), lambda n: on_chunk(n // 2))
            self._transfer_file(str(tmp_p), dst, lambda n: on_chunk(n - n // 2))
        finally:
            tmp_p.unlink(missing_ok=True)

    def _remove_source(self, src: str) -> None:
        if not is_ftp_path(src):
            sp = Path(src)
            if sp.is_dir() and not sp.is_symlink():
                shutil.rmtree(sp)
            elif sp.exists() or sp.is_symlink():
                sp.unlink()
            return
        mount_id, remote = parse_ftp_uri(src)
        ftp = self._mounts.open_ftp(mount_id)
        try:
            _ftp_rm_recursive(ftp, remote)
        finally:
            try:
                ftp.quit()
            except Exception:
                ftp.close()


class _ProgressReader:
    def __init__(self, fh, on_chunk) -> None:
        self._fh = fh
        self._on_chunk = on_chunk

    def read(self, size: int = -1) -> bytes:
        data = self._fh.read(size)
        if data:
            self._on_chunk(len(data))
        return data
