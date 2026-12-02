"""API e servidor web do painel."""
from __future__ import annotations

import asyncio
import logging
import os
import tempfile
from contextlib import asynccontextmanager
from pathlib import Path
from urllib.parse import urlparse

from fastapi import Depends, FastAPI, File, HTTPException, Query, Request, Response, UploadFile, WebSocket, WebSocketDisconnect
from fastapi.responses import FileResponse, JSONResponse
from fastapi.staticfiles import StaticFiles
from pydantic import BaseModel
from starlette.background import BackgroundTask

from . import auth
from . import files as fm
from . import media as media_mod
from .collectors.disks import InventoryService
from .collectors.ipmi import IpmiService
from .collectors.netproc import NetworkProcessMonitor
from .collectors.procs import ProcessTable
from .collectors.system import Sampler, system_info
from .config import DATA_DIR, Settings, UserPrefs
from .energy import EnergyRecorder
from .media import MediaJobManager
from .mounts import MountManager, is_ftp_path
from .transfers import TransferManager

log = logging.getLogger("painel")
STATIC_DIR = Path(__file__).resolve().parent.parent / "static"

settings = Settings()
user_prefs = UserPrefs()
mounts = MountManager()
transfers = TransferManager(mounts)
media_jobs = MediaJobManager()
sampler = Sampler(settings.get)
processes = ProcessTable()
net_procs = NetworkProcessMonitor()
inventory = InventoryService()
ipmi_svc = IpmiService()
energy_rec = EnergyRecorder(sampler, settings.get, DATA_DIR)
SYSTEM = system_info()


@asynccontextmanager
async def lifespan(_: FastAPI):
    if not sampler.is_alive():
        sampler.start()  # thread daemon: encerra junto com o processo
    ipmi_svc.start_sampler()
    if not energy_rec.is_alive():
        energy_rec.start()
    yield
    energy_rec.flush_now()  # grava o balde da hora em curso ao desligar


app = FastAPI(title="Painel", docs_url=None, redoc_url=None, openapi_url=None, lifespan=lifespan)


@app.middleware("http")
async def security_headers(request: Request, call_next):
    response = await call_next(request)
    response.headers.setdefault("X-Content-Type-Options", "nosniff")
    response.headers.setdefault("X-Frame-Options", "DENY")
    response.headers.setdefault("Referrer-Policy", "same-origin")
    response.headers.setdefault(
        "Content-Security-Policy",
        "default-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; "
        "media-src 'self' blob:; frame-src 'self'; "
        "connect-src 'self' ws: wss:; frame-ancestors 'none'; base-uri 'none'; form-action 'self'",
    )
    if request.url.path.startswith("/api/"):
        response.headers["Cache-Control"] = "no-store"
    return response


# --------------------------------------------------------------------------
# Autenticação
# --------------------------------------------------------------------------
def _client_ip(request: Request) -> str:
    return request.client.host if request.client else "?"


def current_user(request: Request) -> str:
    user = auth.sessions.get(request.cookies.get(auth.COOKIE))
    if not user:
        raise HTTPException(status_code=401, detail="Sessão expirada. Entre de novo.")
    return user


class LoginBody(BaseModel):
    username: str
    password: str


@app.post("/api/login")
async def login(body: LoginBody, request: Request, response: Response):
    ip = _client_ip(request)
    wait = auth.throttle.locked_for(ip)
    if wait:
        raise HTTPException(status_code=429, detail=f"Muitas tentativas. Tente de novo em {wait} s.")
    result = await asyncio.to_thread(auth.authenticate, body.username.strip(), body.password)
    if result != "ok":
        auth.throttle.failure(ip)
        await asyncio.sleep(0.8)
        if result == "forbidden":
            raise HTTPException(
                status_code=403,
                detail="Este usuário não tem permissão para usar o painel. Peça para adicioná-lo ao grupo sudo.",
            )
        raise HTTPException(status_code=401, detail="Usuário ou senha incorretos.")
    auth.throttle.success(ip)
    token = auth.sessions.create(body.username.strip())
    secure = request.url.scheme == "https" or request.headers.get("x-forwarded-proto") == "https"
    response.set_cookie(
        auth.COOKIE, token, max_age=auth.SESSION_TTL, httponly=True, samesite="strict", secure=secure, path="/",
    )
    return {"user": body.username.strip()}


@app.post("/api/logout")
async def logout(request: Request, response: Response):
    auth.sessions.delete(request.cookies.get(auth.COOKIE))
    response.delete_cookie(auth.COOKIE, path="/")
    return {"ok": True}


def _user_home(user: str) -> str:
    try:
        import pwd
        home = pwd.getpwnam(user).pw_dir
        if Path(home).is_dir():
            return home
    except Exception:
        pass
    return "/home" if Path("/home").is_dir() else "/"


@app.get("/api/me")
async def me(user: str = Depends(current_user)):
    return {"user": user, "home": _user_home(user)}


# --------------------------------------------------------------------------
# Dados
# --------------------------------------------------------------------------
@app.get("/api/system")
async def get_system(_: str = Depends(current_user)):
    return SYSTEM


@app.get("/api/processes")
async def get_processes(
    sort: str = Query("cpu", pattern="^(cpu|mem)$"),
    limit: int = Query(60, ge=1, le=200),
    _: str = Depends(current_user),
):
    return {"rows": await asyncio.to_thread(processes.top, sort, limit)}


@app.get("/api/network/processes")
async def get_network_processes(local: bool = False, _: str = Depends(current_user)):
    cfg = settings.get()
    data = await asyncio.to_thread(net_procs.snapshot, local, cfg["resolve_dns"])
    data["tool"] = net_procs.available
    return data


@app.get("/api/disks")
async def get_disks(_: str = Depends(current_user)):
    return await asyncio.to_thread(inventory.get)


class IpmiFanBody(BaseModel):
    mode: str  # auto | manual
    target_pct: int | None = None
    profile: str | None = None


@app.get("/api/ipmi")
async def get_ipmi(_: str = Depends(current_user)):
    snap = await asyncio.to_thread(ipmi_svc.snapshot)
    latest = sampler.latest
    snap["fallback_power"] = latest["power"] if latest else None
    return snap


@app.post("/api/ipmi/fan")
async def post_ipmi_fan(body: IpmiFanBody, _: str = Depends(current_user)):
    try:
        ctl = await asyncio.to_thread(
            ipmi_svc.set_fan, mode=body.mode, target_pct=body.target_pct, profile=body.profile,
        )
        return {"fan_control": ctl}
    except ValueError as exc:
        raise HTTPException(status_code=422, detail=str(exc)) from exc
    except RuntimeError as exc:
        raise HTTPException(status_code=400, detail=str(exc)) from exc


# --------------------------------------------------------------------------
# Energia: consumo integrado, custos e fontes
# --------------------------------------------------------------------------
@app.get("/api/energy/summary")
async def energy_summary(_: str = Depends(current_user)):
    return await asyncio.to_thread(energy_rec.summary)


@app.get("/api/energy/history")
async def energy_history(
    grouping: str = Query("day", pattern="^(hour|day|week|month|year)$"),
    days: int = Query(30, ge=1, le=1000),
    _: str = Depends(current_user),
):
    return await asyncio.to_thread(energy_rec.history, grouping, days)


@app.get("/api/energy/profile")
async def energy_profile(days: int = Query(30, ge=1, le=365), _: str = Depends(current_user)):
    return await asyncio.to_thread(energy_rec.profile, days)


class PreferencesBody(BaseModel):
    accent: str | None = None  # nulo volta para a cor padrão


@app.get("/api/preferences")
async def get_preferences(user: str = Depends(current_user)):
    return user_prefs.get(user)


@app.post("/api/preferences")
async def post_preferences(body: PreferencesBody, user: str = Depends(current_user)):
    try:
        return user_prefs.set_accent(user, body.accent)
    except ValueError as exc:
        raise HTTPException(status_code=422, detail=str(exc)) from exc


class SettingsBody(BaseModel):
    power_idle_w: float | None = None
    power_max_w: float | None = None
    resolve_dns: bool | None = None
    beta_media_drives: bool | None = None
    energy_price_per_kwh: float | None = None
    energy_currency: str | None = None


@app.get("/api/settings")
async def get_settings(_: str = Depends(current_user)):
    latest = sampler.latest
    return {"settings": settings.get(), "power": latest["power"] if latest else None}


@app.post("/api/settings")
async def post_settings(body: SettingsBody, _: str = Depends(current_user)):
    patch = {k: v for k, v in body.model_dump().items() if v is not None}
    try:
        return {"settings": settings.update(patch)}
    except ValueError as exc:
        raise HTTPException(status_code=422, detail=str(exc)) from exc


# --------------------------------------------------------------------------
# Tempo real
# --------------------------------------------------------------------------
def _same_origin(websocket: WebSocket) -> bool:
    origin = websocket.headers.get("origin")
    if not origin:
        return True
    return urlparse(origin).netloc == websocket.headers.get("host")


@app.websocket("/ws/metrics")
async def metrics_socket(websocket: WebSocket):
    token = websocket.cookies.get(auth.COOKIE)
    if not _same_origin(websocket) or not auth.sessions.get(token):
        await websocket.close(code=4401)
        return
    await websocket.accept()
    try:
        await websocket.send_json({"type": "hello", "system": SYSTEM, "history": sampler.history()})
        last = 0.0
        while True:
            if not auth.sessions.get(token):
                await websocket.close(code=4401)
                return
            sample = sampler.latest
            if sample and sample["ts"] != last:
                last = sample["ts"]
                await websocket.send_json({"type": "sample", **sample})
            await asyncio.sleep(0.4)
    except (WebSocketDisconnect, RuntimeError):
        return


# --------------------------------------------------------------------------
# Gerenciador de arquivos, montagens de rede e transferências
# --------------------------------------------------------------------------
class MkdirBody(BaseModel):
    path: str
    name: str


class RenameBody(BaseModel):
    path: str
    new_name: str


class DeleteBody(BaseModel):
    path: str


class MoveBody(BaseModel):
    src: str
    dst_dir: str


class CopyBody(BaseModel):
    src: str
    dst_dir: str


class MountCreateBody(BaseModel):
    kind: str  # "smb" | "ftp"
    name: str = ""
    host: str
    share: str = ""
    port: int | None = None
    username: str = ""
    password: str = ""
    domain: str = ""
    tls: bool = False
    base_path: str = "/"


class TransferCreateBody(BaseModel):
    op: str  # "copy" | "move"
    sources: list[str]
    dst_dir: str


def _resolve_path(path: str | None) -> str:
    if not path:
        return "/"
    return path


def _serve_file(path: str, disposition: str):
    if is_ftp_path(path):
        try:
            tmp_path, name, mime = fm.ftp_download_to_temp(path, mounts)
        except Exception as exc:
            raise HTTPException(status_code=404, detail=str(exc)) from exc
        return FileResponse(
            path=str(tmp_path),
            filename=name,
            media_type=mime,
            content_disposition_type=disposition,
            background=BackgroundTask(lambda: tmp_path.unlink(missing_ok=True)),
        )
    p = Path(path).resolve()
    if not p.exists() or not p.is_file():
        raise HTTPException(status_code=404, detail="Arquivo não encontrado.")
    mime = fm.get_mime(str(p))
    return FileResponse(
        path=str(p),
        filename=p.name,
        media_type=mime,
        content_disposition_type=disposition,
    )


@app.get("/api/files/places")
async def files_places(user: str = Depends(current_user)):
    inv = await asyncio.to_thread(inventory.get)
    pools = [
        {"name": p["name"], "level": p["level"], "path": p["mountpoint"], "type": p["type_label"]}
        for p in inv.get("pools", [])
        if p.get("mountpoint")
    ]
    disks = []
    seen_paths = {p["path"] for p in pools}
    for d in inv.get("disks", []):
        if d.get("pools"):
            continue
        for part in d.get("partitions", []):
            for m in part.get("mounts", []):
                mp = m.get("path")
                if mp and mp not in seen_paths and mp not in ("/", "/boot", "/boot/efi"):
                    seen_paths.add(mp)
                    disks.append({"name": part.get("label") or d["id"], "path": mp, "kind": d["kind_label"]})
    return {
        "home": _user_home(user),
        "pools": pools,
        "disks": disks,
        "mounts": await asyncio.to_thread(mounts.list_mounts),
    }


@app.get("/api/files/list")
async def files_list(path: str = Query("/"), _: str = Depends(current_user)):
    return await asyncio.to_thread(fm.list_dir, _resolve_path(path), mounts)


@app.get("/api/files/download")
async def files_download(path: str = Query(...), _: str = Depends(current_user)):
    return await asyncio.to_thread(_serve_file, path, "attachment")


@app.get("/api/files/view")
async def files_view(path: str = Query(...), _: str = Depends(current_user)):
    """Retorna o arquivo para visualização inline no navegador."""
    return await asyncio.to_thread(_serve_file, path, "inline")


@app.post("/api/files/upload")
async def files_upload(
    path: str = Query(...),
    file: UploadFile = File(...),
    user: str = Depends(current_user),
):
    safe_name = Path(file.filename or "arquivo").name
    if not safe_name or safe_name in (".", ".."):
        raise HTTPException(status_code=422, detail="Nome de arquivo inválido.")

    if is_ftp_path(path):
        fd, tmp = tempfile.mkstemp(prefix="painel-up-")
        os.close(fd)
        tmp_p = Path(tmp)
        size = 0
        try:
            with tmp_p.open("wb") as fh:
                while chunk := await file.read(1024 * 1024):
                    fh.write(chunk)
                    size += len(chunk)
            dest_uri = await asyncio.to_thread(fm.ftp_upload_file, path, safe_name, tmp_p, mounts)
            return {"ok": True, "path": dest_uri, "size": size}
        except Exception as exc:
            raise HTTPException(status_code=400, detail=str(exc)) from exc
        finally:
            tmp_p.unlink(missing_ok=True)

    target_dir = Path(path).resolve()
    if not target_dir.is_dir():
        raise HTTPException(status_code=404, detail="Pasta de destino não encontrada.")
    dest = target_dir / safe_name
    size = 0
    try:
        with dest.open("wb") as fh:
            while chunk := await file.read(1024 * 1024):
                fh.write(chunk)
                size += len(chunk)
        fm._chown_to_user(dest, user)
        return {"ok": True, "path": str(dest), "size": size}
    except (PermissionError, OSError) as exc:
        raise HTTPException(status_code=403, detail=str(exc)) from exc


@app.post("/api/files/mkdir")
async def files_mkdir(body: MkdirBody, user: str = Depends(current_user)):
    result = await asyncio.to_thread(fm.make_dir, body.path, body.name, user, mounts)
    if "error" in result:
        raise HTTPException(status_code=400, detail=result["error"])
    return result


@app.post("/api/files/rename")
async def files_rename(body: RenameBody, _: str = Depends(current_user)):
    result = await asyncio.to_thread(fm.rename_entry, body.path, body.new_name, mounts)
    if "error" in result:
        raise HTTPException(status_code=400, detail=result["error"])
    return result


@app.post("/api/files/delete")
async def files_delete(body: DeleteBody, _: str = Depends(current_user)):
    result = await asyncio.to_thread(fm.delete_entry, body.path, mounts)
    if "error" in result:
        raise HTTPException(status_code=400, detail=result["error"])
    return result


@app.post("/api/files/move")
async def files_move(body: MoveBody, user: str = Depends(current_user)):
    try:
        return transfers.enqueue(op="move", sources=[body.src], dst_dir=body.dst_dir, user=user)
    except ValueError as exc:
        raise HTTPException(status_code=400, detail=str(exc)) from exc


@app.post("/api/files/copy")
async def files_copy(body: CopyBody, user: str = Depends(current_user)):
    try:
        return transfers.enqueue(op="copy", sources=[body.src], dst_dir=body.dst_dir, user=user)
    except ValueError as exc:
        raise HTTPException(status_code=400, detail=str(exc)) from exc


# --------------------------------------------------------------------------
# Montagens de rede (SMB e FTP)
# --------------------------------------------------------------------------
@app.get("/api/files/mounts")
async def get_mounts(_: str = Depends(current_user)):
    return {"mounts": await asyncio.to_thread(mounts.list_mounts)}


@app.post("/api/files/mounts")
async def create_mount(body: MountCreateBody, _: str = Depends(current_user)):
    try:
        if body.kind == "smb":
            item = await asyncio.to_thread(
                mounts.add_smb,
                name=body.name,
                host=body.host,
                share=body.share,
                username=body.username,
                password=body.password,
                domain=body.domain,
                port=body.port or 445,
            )
            return {"mount": item}
        if body.kind == "ftp":
            item = await asyncio.to_thread(
                mounts.add_ftp,
                name=body.name,
                host=body.host,
                port=body.port or 21,
                username=body.username,
                password=body.password,
                tls=body.tls,
                base_path=body.base_path,
            )
            return {"mount": item}
        raise HTTPException(status_code=422, detail="Tipo de montagem inválido (use 'smb' ou 'ftp').")
    except ValueError as exc:
        raise HTTPException(status_code=422, detail=str(exc)) from exc
    except RuntimeError as exc:
        raise HTTPException(status_code=400, detail=str(exc)) from exc


@app.post("/api/files/mounts/{mount_id}/remount")
async def remount_smb(mount_id: str, _: str = Depends(current_user)):
    try:
        return {"mount": await asyncio.to_thread(mounts.remount_smb, mount_id)}
    except FileNotFoundError as exc:
        raise HTTPException(status_code=404, detail=str(exc)) from exc
    except RuntimeError as exc:
        raise HTTPException(status_code=400, detail=str(exc)) from exc


@app.delete("/api/files/mounts/{mount_id}")
async def delete_mount(mount_id: str, _: str = Depends(current_user)):
    try:
        return await asyncio.to_thread(mounts.remove_mount, mount_id)
    except FileNotFoundError as exc:
        raise HTTPException(status_code=404, detail=str(exc)) from exc
    except RuntimeError as exc:
        raise HTTPException(status_code=400, detail=str(exc)) from exc


# --------------------------------------------------------------------------
# Transferências em segundo plano
# --------------------------------------------------------------------------
@app.get("/api/transfers")
async def list_transfers(_: str = Depends(current_user)):
    return {"jobs": transfers.list_jobs()}


@app.post("/api/transfers")
async def start_transfer(body: TransferCreateBody, user: str = Depends(current_user)):
    try:
        job = transfers.enqueue(op=body.op, sources=body.sources, dst_dir=body.dst_dir, user=user)
        return {"job": job}
    except ValueError as exc:
        raise HTTPException(status_code=422, detail=str(exc)) from exc


@app.post("/api/transfers/{job_id}/cancel")
async def cancel_transfer(job_id: str, _: str = Depends(current_user)):
    try:
        return {"job": transfers.cancel(job_id)}
    except FileNotFoundError as exc:
        raise HTTPException(status_code=404, detail=str(exc)) from exc


@app.delete("/api/transfers")
async def clear_transfers(_: str = Depends(current_user)):
    return transfers.clear_finished()


# --------------------------------------------------------------------------
# Mídias removíveis: Fitas LTO e CD/DVD (recurso beta)
# --------------------------------------------------------------------------
def require_beta_media(user: str = Depends(current_user)) -> str:
    if not settings.get().get("beta_media_drives"):
        raise HTTPException(
            status_code=403,
            detail="O suporte beta a fitas LTO e CD/DVD está desativado em Configurações.",
        )
    return user


async def _run_media_job(fn):
    try:
        # A validação pode percorrer árvores grandes para calcular o total;
        # não bloqueia o loop assíncrono nem as métricas em tempo real.
        return {"job": await asyncio.to_thread(fn)}
    except ValueError as exc:
        raise HTTPException(status_code=422, detail=str(exc)) from exc
    except (FileNotFoundError, FileExistsError) as exc:
        raise HTTPException(status_code=400, detail=str(exc)) from exc
    except RuntimeError as exc:
        raise HTTPException(status_code=400, detail=str(exc)) from exc


class LtoControlBody(BaseModel):
    device: str
    action: str  # status | rewind | eod | retension | fsf | bsf | erase | eject | offline


class LtoListBody(BaseModel):
    device: str
    rewind_first: bool = True
    block_factor: int | None = None


class LtoReadBody(BaseModel):
    device: str
    dst_dir: str
    rewind_first: bool = True
    members: list[str] = []
    block_factor: int | None = None


class LtoWriteBody(BaseModel):
    device: str
    sources: list[str]
    mode: str = "append"  # append | overwrite
    block_factor: int | None = None


class OpticalControlBody(BaseModel):
    device: str
    action: str  # mount | umount | eject | close_tray | blank_fast | blank_all


class OpticalReadIsoBody(BaseModel):
    device: str
    dst_dir: str
    filename: str = "disco.iso"


class OpticalWriteIsoBody(BaseModel):
    device: str
    iso_path: str
    speed: int | None = None
    eject_after: bool = True


class OpticalWriteFilesBody(BaseModel):
    device: str
    sources: list[str]
    volume_label: str = "COBALTDECK"
    multisession: bool = False
    speed: int | None = None
    eject_after: bool = True


@app.get("/api/media/devices")
async def media_devices(_: str = Depends(require_beta_media)):
    return await asyncio.to_thread(media_mod.list_media_inventory)


@app.get("/api/media/jobs")
async def media_jobs_list(_: str = Depends(require_beta_media)):
    return {"jobs": media_jobs.list_jobs()}


@app.get("/api/media/jobs/{job_id}")
async def media_job_detail(job_id: str, _: str = Depends(require_beta_media)):
    try:
        return {"job": media_jobs.get_job(job_id)}
    except FileNotFoundError as exc:
        raise HTTPException(status_code=404, detail=str(exc)) from exc


@app.post("/api/media/jobs/{job_id}/cancel")
async def media_job_cancel(job_id: str, _: str = Depends(require_beta_media)):
    try:
        return {"job": media_jobs.cancel(job_id)}
    except FileNotFoundError as exc:
        raise HTTPException(status_code=404, detail=str(exc)) from exc


@app.delete("/api/media/jobs")
async def media_jobs_clear(_: str = Depends(require_beta_media)):
    return media_jobs.clear_finished()


@app.post("/api/media/lto/control")
async def media_lto_control(body: LtoControlBody, user: str = Depends(require_beta_media)):
    if body.action == "status":
        try:
            return await asyncio.to_thread(media_mod.lto_quick_status, body.device)
        except ValueError as exc:
            raise HTTPException(status_code=422, detail=str(exc)) from exc
        except RuntimeError as exc:
            raise HTTPException(status_code=400, detail=str(exc)) from exc
    action = "offline" if body.action == "eject" else body.action
    return await _run_media_job(lambda: media_jobs.enqueue_lto_control(device=body.device, action=action, user=user))


@app.post("/api/media/lto/list")
async def media_lto_list(body: LtoListBody, user: str = Depends(require_beta_media)):
    return await _run_media_job(
        lambda: media_jobs.enqueue_lto_list(
            device=body.device, rewind_first=body.rewind_first, block_factor=body.block_factor, user=user,
        )
    )


@app.post("/api/media/lto/read")
async def media_lto_read(body: LtoReadBody, user: str = Depends(require_beta_media)):
    return await _run_media_job(
        lambda: media_jobs.enqueue_lto_read(
            device=body.device,
            dst_dir=body.dst_dir,
            rewind_first=body.rewind_first,
            members=body.members,
            block_factor=body.block_factor,
            user=user,
        )
    )


@app.post("/api/media/lto/write")
async def media_lto_write(body: LtoWriteBody, user: str = Depends(require_beta_media)):
    return await _run_media_job(
        lambda: media_jobs.enqueue_lto_write(
            device=body.device,
            sources=body.sources,
            mode=body.mode,
            block_factor=body.block_factor,
            user=user,
        )
    )


@app.post("/api/media/optical/control")
async def media_optical_control(body: OpticalControlBody, user: str = Depends(require_beta_media)):
    if body.action in ("blank_fast", "blank_all"):
        mode = "fast" if body.action == "blank_fast" else "all"
        return await _run_media_job(lambda: media_jobs.enqueue_optical_blank(device=body.device, mode=mode, user=user))
    try:
        return await asyncio.to_thread(media_mod.optical_control, body.device, body.action)
    except ValueError as exc:
        raise HTTPException(status_code=422, detail=str(exc)) from exc
    except RuntimeError as exc:
        raise HTTPException(status_code=400, detail=str(exc)) from exc


@app.post("/api/media/optical/read_iso")
async def media_optical_read_iso(body: OpticalReadIsoBody, user: str = Depends(require_beta_media)):
    return await _run_media_job(
        lambda: media_jobs.enqueue_optical_read_iso(
            device=body.device, dst_dir=body.dst_dir, filename=body.filename, user=user,
        )
    )


@app.post("/api/media/optical/write_iso")
async def media_optical_write_iso(body: OpticalWriteIsoBody, user: str = Depends(require_beta_media)):
    return await _run_media_job(
        lambda: media_jobs.enqueue_optical_write_iso(
            device=body.device, iso_path=body.iso_path, speed=body.speed, eject_after=body.eject_after, user=user,
        )
    )


@app.post("/api/media/optical/write_files")
async def media_optical_write_files(body: OpticalWriteFilesBody, user: str = Depends(require_beta_media)):
    return await _run_media_job(
        lambda: media_jobs.enqueue_optical_write_files(
            device=body.device,
            sources=body.sources,
            volume_label=body.volume_label,
            multisession=body.multisession,
            speed=body.speed,
            eject_after=body.eject_after,
            user=user,
        )
    )


# --------------------------------------------------------------------------
# Terminal PTY
# --------------------------------------------------------------------------
@app.websocket("/ws/terminal")
async def terminal_socket(websocket: WebSocket):
    token = websocket.cookies.get(auth.COOKIE)
    user = auth.sessions.get(token)
    if not _same_origin(websocket) or not user:
        await websocket.close(code=4401)
        return
    await websocket.accept()
    try:
        # Importa somente em Linux; em outros SO o módulo falha graciosamente.
        from .terminal import pty_session
        await pty_session(websocket, user)
    except ImportError:
        await websocket.send_json({"t": "err", "msg": "Terminal não disponível neste sistema operacional."})
    except (WebSocketDisconnect, RuntimeError):
        pass


# --------------------------------------------------------------------------
# Páginas
# --------------------------------------------------------------------------
@app.get("/", include_in_schema=False)
async def index():
    return FileResponse(STATIC_DIR / "index.html")


app.mount("/", StaticFiles(directory=STATIC_DIR), name="static")
