#!/usr/bin/env python3
"""Paridade Python ↔ Rust do CobaltDeck.

Sobe os dois backends com os MESMOS dados semeados (baldes de energia, tarifa,
preferências), chama os mesmos endpoints em ambos e compara os JSON:
- /api/system: igualdade exata
- /api/settings, /api/preferences: igualdade exata
- /api/energy/history (day/week/month/year): igualdade exata após remover o
  ponto da hora em curso (que recebe integração ao vivo em cada servidor)
- /api/energy/profile: linhas iguais exceto a hora em curso
- /api/energy/summary: estrutura e chaves iguais + totais coerentes
- erros: 401 (sem sessão), mensagens de validação de settings, grouping inválido
- /api/processes: mesmo formato de linha (chaves e tipos)
- /api/transfers: copy/move em segundo plano, erros e cancelamento

Uso: python3 rust/tests/paridade.py
"""
import json
import math
import os
import shutil
import socket
import ssl
import struct
import subprocess
import sys
import tempfile
import time
import base64
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

RAIZ = Path(__file__).resolve().parent.parent.parent
CHECAGENS = 0
FALHAS: list[str] = []


MOCK_IPMI = {
    "bmc": {"manufacturer": "Dell Inc.", "product": "PowerEdge R750", "firmware": "2.86"},
    "dcmi": {"instant_w": 148.0, "min_w": 120.0, "max_w": 210.0, "avg_w": 150.0, "state": "active"},
    "sensors": [
        {"name": "PS1 Voltage 1", "category": "voltage", "value": 231.5, "unit": "Volts", "status": "ok"},
        {"name": "PS1 Input Current", "category": "current", "value": 0.72, "unit": "Amps", "status": "ok"},
        {"name": "PS1 Power", "category": "power", "value": 148, "unit": "Watts", "status": "ok"},
        {"name": "PS2 Voltage 1", "category": "voltage", "value": 229.8, "unit": "Volts", "status": "ok"},
        {"name": "PS2 Input Current", "category": "current", "value": 0.03, "unit": "Amps", "status": "ok"},
        {"name": "CPU Fan1", "category": "fan", "value": 4320, "unit": "RPM", "status": "ok"},
        {"name": "CPU1 Temp", "category": "temp", "value": 46, "unit": "degrees C", "status": "ok"},
    ],
}

MOCK_DISKS = {
    "lsblk": [
        {"name": "sda", "kname": "sda", "path": "/dev/sda", "type": "disk", "size": "500107862016",
         "rota": "1", "tran": "sata", "model": "WDC WD5000AZLX", "vendor": "ATA", "serial": "WD-123",
         "fstype": None, "mountpoints": None, "label": None, "uuid": None, "ro": "0", "hotplug": "0",
         "children": [
             {"name": "sda1", "kname": "sda1", "type": "part", "size": "107374182400", "fstype": "ext4",
              "mountpoints": ["/"], "label": "raiz", "uuid": "abc-1", "ro": "0"},
             {"name": "sda2", "kname": "sda2", "type": "part", "size": "392736792576",
              "fstype": "linux_raid_member", "mountpoints": None, "label": None, "uuid": None, "ro": "0"},
         ]},
        {"name": "sdb", "kname": "sdb", "path": "/dev/sdb", "type": "disk", "size": "500107862016",
         "rota": "1", "tran": "sata", "model": "WDC WD5000AZLX", "vendor": "ATA", "serial": "WD-456",
         "fstype": None, "mountpoints": None, "ro": "0", "hotplug": "0", "children": [
             {"name": "sdb1", "kname": "sdb1", "type": "part", "size": "392736792576",
              "fstype": "linux_raid_member", "mountpoints": None, "ro": "0"}]},
        {"name": "md0", "kname": "md0", "type": "raid1", "size": "392736743424", "fstype": "ext4",
         "mountpoints": ["/dados"], "label": "raid", "uuid": "md-uuid", "ro": "0"},
    ],
    "mdstat": "md0 : active raid1 sdb1[1] sda2[0]\n      392736743424 blocks super 1.2 [2/2] [UU]\n",
    "zpool_list": None,
    "zpool_status": None,
    "zfs_list": None,
}


def seed_energy(dirpath: Path, dias: int = 9) -> None:
    """Baldes sintéticos idênticos para os dois backends (âncora: meia-noite local).

    Semeia `dias` dias passados completos no histórico e o balde da hora
    corrente em `energy_current.json` — o MESMO formato que o coletor grava.
    Sem esse arquivo, o coletor considera que o balde da hora atual "recomeça":
    a primeira integração ao vivo substitui o balde semeado (quirk do Python),
    então um backend podia contar 9/10 dias e totais diferentes conforme o
    instante da consulta. Com o arquivo, os dois já abrem o dia corrente e
    apenas somam a integração ao vivo.
    """
    now = time.time()
    lt = time.localtime(now)

    def bucket(ts: float, hora: int) -> dict:
        w = 110 + 60 * math.exp(-((hora - 14) ** 2) / 18) + 25 * math.sin(hora / 3.8)
        return {
            "h": ts, "wh": round(w, 2), "wmax": round(w * 1.15, 1), "n": 720,
            "src": "IPMI (máquina inteira)", "price": 0.85,
        }

    linhas = []
    for d in range(dias, 0, -1):
        dia = time.mktime((lt.tm_year, lt.tm_mon, lt.tm_mday - d, 0, 0, 0, 0, 0, -1))
        for hora in range(24):
            linhas.append(json.dumps(bucket(dia + hora * 3600, hora), separators=(",", ":")))
    (dirpath / "energy_history.jsonl").write_text("\n".join(linhas) + "\n")

    dia_atual = time.mktime((lt.tm_year, lt.tm_mon, lt.tm_mday, 0, 0, 0, 0, 0, -1))
    atual = bucket(dia_atual + lt.tm_hour * 3600, lt.tm_hour)
    (dirpath / "energy_current.json").write_text(
        json.dumps(atual, separators=(",", ":"))
    )


def req_raw(porta: int, path: str, cookie: str | None = None, method: str = "GET", data: bytes | None = None,
            content_type: str | None = None):
    r = urllib.request.Request(f"http://127.0.0.1:{porta}{path}", method=method)
    if cookie:
        r.add_header("Cookie", cookie)
    if data is not None:
        r.data = data
    if content_type:
        r.add_header("Content-Type", content_type)
    try:
        with urllib.request.urlopen(r, timeout=15) as resp:
            return resp.status, resp.read(), dict(resp.headers)
    except urllib.error.HTTPError as exc:
        try:
            return exc.code, exc.read(), dict(exc.headers)
        except Exception:
            return exc.code, b"", {}


def req_multipart(porta: int, path: str, cookie: str, filename: str, content: bytes):
    fronteira = "cobalt-paridade-7f3a"
    corpo = (
        f"--{fronteira}\r\n"
        f'Content-Disposition: form-data; name="file"; filename="{filename}"\r\n'
        f"Content-Type: application/octet-stream\r\n\r\n"
    ).encode() + content + f"\r\n--{fronteira}--\r\n".encode()
    return req_raw(porta, f"{path}", cookie, "POST", corpo, f"multipart/form-data; boundary={fronteira}")


def sem_volatile(obj):
    """Remove campos que divergem por natureza (mtime, ts)."""
    if isinstance(obj, dict):
        return {k: (None if k in ("mtime", "ts") else sem_volatile(v)) for k, v in obj.items()}
    if isinstance(obj, list):
        return [sem_volatile(x) for x in obj]
    return obj


def secao_files(porta: int, cookie: str, base: str) -> dict:
    """Mesma sequência de operações; devolve as respostas normalizadas."""
    r: dict = {}
    r["list_vazia"] = sem_volatile(req(porta, f"/api/files/list?path={base}", cookie)[1])
    r["mkdir"] = req(porta, "/api/files/mkdir", cookie, "POST", {"path": base, "name": "nova"})
    r["mkdir_dup"] = req(porta, "/api/files/mkdir", cookie, "POST", {"path": base, "name": "nova"})[1]
    r["rename"] = req(porta, "/api/files/rename", cookie, "POST",
                      {"path": f"{base}/nova", "new_name": "renomeada"})
    r["mkdir_raiz_invalida"] = req(porta, "/api/files/mkdir", cookie, "POST",
                                   {"path": base, "name": "a/b"})[1]
    st_up, body_up, _ = req_multipart(porta, f"/api/files/upload?path={base}", cookie,
                                      "nota.txt", "conteúdo de teste CobaltDeck\n".encode())
    try:
        body_up = json.loads(body_up.decode())
    except Exception:
        pass
    r["upload"] = [st_up, body_up]  # headers de transporte (date/server) não fazem parte da API
    r["list_apos"] = sem_volatile(req(porta, f"/api/files/list?path={base}", cookie)[1])
    _, bruto_apos = req(porta, f"/api/files/list?path={base}", cookie)
    entrada = next((e for e in bruto_apos.get("entries", []) if e.get("name") == "nota.txt"), {})
    # mtime é float com fração em segundos (como os.stat().st_mtime no Python);
    # `sem_volatile` remove o campo da comparação estrutural, então conferimos
    # aqui contra o stat real do arquivo recém-enviado.
    r["mtime_confere"] = (
        isinstance(entrada.get("mtime"), float)
        and abs(entrada["mtime"] - os.stat(f"{base}/nota.txt").st_mtime) < 1e-6
    )
    st, dl, hdrs = req_raw(porta, f"/api/files/download?path={base}/nota.txt", cookie)
    r["download_bytes"] = dl.decode()
    r["download_cd"] = hdrs.get("Content-Disposition", "")
    r["download_ct"] = hdrs.get("Content-Type", "")
    r["view_status"] = req_raw(porta, f"/api/files/view?path={base}/nota.txt", cookie)[0]
    unicode_name = "relatório técnico.txt"
    Path(base, unicode_name).write_text("conteúdo")
    st, raw, headers = req_raw(porta, f"/api/files/download?path={urllib.parse.quote(f'{base}/{unicode_name}')}", cookie)
    disposition = next((value for key, value in headers.items() if key.lower() == "content-disposition"), "")
    r["download_nome_acentuado"] = (st, raw.decode(), disposition)
    Path(base, unicode_name).unlink()
    st, raw, _ = req_multipart(porta, f"/api/files/upload?path={base}/inexistente", cookie, "nota.txt", b"x")
    r["upload_pasta_inexistente"] = (st, json.loads(raw))
    r["download_inexistente"] = req(porta, f"/api/files/download?path={base}/fantasma.bin", cookie)
    r["delete"] = req(porta, "/api/files/delete", cookie, "POST", {"path": f"{base}/nota.txt"})[1]
    r["delete_dir"] = req(porta, "/api/files/delete", cookie, "POST", {"path": f"{base}/renomeada"})[1]
    r["delete_raiz"] = req(porta, "/api/files/delete", cookie, "POST", {"path": "/"})[1]
    r["list_final"] = sem_volatile(req(porta, f"/api/files/list?path={base}", cookie)[1])
    return r


def _arvore(raiz: str) -> dict:
    """Instantâneo comparável: pastas (mode) e arquivos (mode, mtime, md5)."""
    import hashlib
    out: dict = {}
    for r, dirs, files in os.walk(raiz):
        for nome in dirs:
            p = os.path.join(r, nome)
            st = os.lstat(p)
            out[os.path.relpath(p, raiz)] = ["dir", st.st_mode & 0o7777]
        for nome in files:
            p = os.path.join(r, nome)
            st = os.lstat(p)
            with open(p, "rb") as f:
                dig = hashlib.md5(f.read()).hexdigest()
            out[os.path.relpath(p, raiz)] = ["file", st.st_mode & 0o7777, st.st_mtime, dig]
    return out


def _nub_job(j: dict, *extras: str) -> dict:
    """Remove campos voláteis do job (ids e carimbos de tempo por padrão)."""
    j = dict(j)
    for k in ("id", "created_at", "started_at", "finished_at", *extras):
        j.pop(k, None)
    return j


def secao_transfers(porta: int, cookie: str, work: Path) -> dict:
    """Mesma sequência de transferências; devolve respostas normalizadas."""
    XFER_SRC = str(work / "paridade-xfer-src")
    XFER_DST = str(work / "paridade-xfer-dst")
    XFER_MOV = str(work / "paridade-xfer-mov")
    XFER_MOV_DST = str(work / "paridade-xfer-mov-dst")
    XFER_GRANDE = str(work / "paridade-xfer-grande")
    XFER_GRANDE_DST = str(work / "paridade-xfer-grande-dst")
    def seed_xfer():
        shutil.rmtree(XFER_SRC, ignore_errors=True)
        shutil.rmtree(XFER_DST, ignore_errors=True)
        os.makedirs(f"{XFER_SRC}/sub")
        os.makedirs(XFER_DST)
        open(f"{XFER_SRC}/a.txt", "wb").write(b"alpha\n")
        open(f"{XFER_SRC}/sub/b.bin", "wb").write((b"cobaltdeck-paridade-" * 15790)[:300007])
        for p in (f"{XFER_SRC}/a.txt", f"{XFER_SRC}/sub/b.bin"):
            os.utime(p, (1600000000, 1600000000))

    def seed_mov():
        shutil.rmtree(XFER_MOV, ignore_errors=True)
        shutil.rmtree(XFER_MOV_DST, ignore_errors=True)
        os.makedirs(XFER_MOV)
        os.makedirs(XFER_MOV_DST)
        open(f"{XFER_MOV}/x.txt", "w").write("x\n")
        os.utime(f"{XFER_MOV}/x.txt", (1600000001, 1600000001))

    def seed_grande():
        shutil.rmtree(XFER_GRANDE, ignore_errors=True)
        shutil.rmtree(XFER_GRANDE_DST, ignore_errors=True)
        os.makedirs(XFER_GRANDE)
        os.makedirs(XFER_GRANDE_DST)
        # esparso: a cópia lê 128 MiB de zeros — tempo de sobra para cancelar
        with open(f"{XFER_GRANDE}/dados.bin", "wb") as f:
            f.truncate(128 * 1024 * 1024)

    def acha_job(jid: str):
        _, data = req(porta, "/api/transfers", cookie)
        for j in data.get("jobs", []):
            if j.get("id") == jid:
                return j
        return None

    def espera_terminal(jid: str, timeout: float = 30.0):
        fim = time.time() + timeout
        while time.time() < fim:
            j = acha_job(jid)
            if j and j.get("status") in ("done", "error", "cancelled"):
                return j
            time.sleep(0.08)
        return None

    r: dict = {}
    # 1. copy de pasta recursiva (progresso, contagens e copystat)
    seed_xfer()
    st1, r1 = req(porta, "/api/transfers", cookie, "POST",
                  {"op": "copy", "sources": [XFER_SRC], "dst_dir": XFER_DST})
    # o snapshot do enqueue é uma foto de um dict vivo: no Python o worker pode
    # marcar "running" antes do return — compara só o contrato estável
    r["copy_enqueue"] = [st1, _nub_job(r1.get("job", {}), "status", "started_at",
                                       "bytes_done", "bytes_total", "files_done",
                                       "files_total", "current_file", "speed_bps")]
    job1 = espera_terminal(r1["job"]["id"])
    r["copy_final"] = _nub_job(job1) if job1 else None
    r["copy_arvore"] = _arvore(XFER_DST)

    # 2. move no mesmo dispositivo: instantâneo via rename
    seed_mov()
    st2, r2 = req(porta, "/api/transfers", cookie, "POST",
                  {"op": "move", "sources": [XFER_MOV], "dst_dir": XFER_MOV_DST})
    job2 = espera_terminal(r2["job"]["id"])
    r["move_final"] = _nub_job(job2) if job2 else None
    r["move_arvore"] = _arvore(XFER_MOV_DST)
    r["move_origem_sumiu"] = not os.path.exists(XFER_MOV)

    # 3. erros síncronos (422) e /api/files/move (400)
    r["erro_op"] = req(porta, "/api/transfers", cookie, "POST",
                       {"op": "apagar", "sources": ["/tmp"], "dst_dir": "/tmp"})
    r["erro_vazia"] = req(porta, "/api/transfers", cookie, "POST",
                          {"op": "copy", "sources": [], "dst_dir": "/tmp"})
    r["erro_dst"] = req(porta, "/api/transfers", cookie, "POST",
                        {"op": "copy", "sources": ["/tmp"], "dst_dir": "/tmp/inexistente-xyz"})
    r["erro_400_mesmos"] = req(porta, "/api/files/move", cookie, "POST",
                               {"src": f"{XFER_DST}/paridade-xfer-src", "dst_dir": XFER_DST})

    # 4. erro no worker: pasta para dentro dela mesma
    alvo = f"{XFER_DST}/paridade-xfer-src"
    st3, r3 = req(porta, "/api/transfers", cookie, "POST",
                  {"op": "copy", "sources": [alvo], "dst_dir": alvo})
    job3 = espera_terminal(r3["job"]["id"])
    r["erro_dentro_si"] = [st3, _nub_job(job3, "bytes_done", "speed_bps", "current_file",
                                         "bytes_total", "files_total", "files_done") if job3 else None]

    # 5. cancelamento de cópia grande (o status final é determinístico; o
    #    campo `error` não: None se pegou a fila, msg se pegou em execução)
    seed_grande()
    st4, r4 = req(porta, "/api/transfers", cookie, "POST",
                  {"op": "copy", "sources": [XFER_GRANDE], "dst_dir": XFER_GRANDE_DST})
    st5, r5 = req(porta, f"/api/transfers/{r4['job']['id']}/cancel", cookie, "POST")
    r["cancel_snapshot"] = [st5, r5.get("job", {}).get("id") == r4["job"]["id"]]
    job4 = espera_terminal(r4["job"]["id"])
    r["cancel_final_status"] = job4.get("status") if job4 else None
    r["cancel_404"] = req(porta, "/api/transfers/nao-existe/cancel", cookie, "POST")
    r["clear"] = req(porta, "/api/transfers", cookie, "DELETE")
    _, lista = req(porta, "/api/transfers", cookie)
    r["jobs_apos_clear"] = sorted(j.get("status", "?") for j in lista.get("jobs", []))
    return r


# --------------------------------------------------------------------------
# 10f. Montagens FTP: mini servidor FTP de teste + mesma sequência nos dois
# --------------------------------------------------------------------------
FTP_ARQUIVO = "relatorio.txt"
FTP_RENOMEADO = "relatorio-v2.txt"
FTP_BINARIO = "dados.bin"
FTP_CONTEUDO = "Relatório CobaltDeck — paridade FTP\nacentuação: ção, ãõ, ü\n".encode("utf-8")
FTP_CONTEUDO_BIN = bytes(range(256)) * 257  # 65_792 bytes determinísticos
FTP_CAMPOS = (
    "mount_create", "mounts_list", "list_vazia", "mkdir", "upload", "list_docs",
    "download", "view", "rename", "delete_arq", "delete_docs",
    "xfer_ftp_para_local_job", "xfer_ftp_para_local_arvore",
    "xfer_local_para_ftp_job", "xfer_local_para_ftp_list",
    "xfer_local_para_ftp_bytes", "mount_delete",
)


def _nub_uri(obj, mount_id: str):
    """Troca o id do mount (que pode sufixar -2/-3) por <id> em strings aninhadas."""
    if isinstance(obj, dict):
        return {k: _nub_uri(v, mount_id) for k, v in obj.items()}
    if isinstance(obj, list):
        return [_nub_uri(x, mount_id) for x in obj]
    if isinstance(obj, str) and mount_id:
        return obj.replace(mount_id, "<id>")
    return obj


def _nub_mount(m, mount_id: str):
    """Mount sem o campo id (o path já carrega o id — normalizado por _nub_uri)."""
    if not isinstance(m, dict):
        return m
    return _nub_uri({k: v for k, v in m.items() if k != "id"}, mount_id)


def _arvore_simples(raiz: str) -> dict:
    """Tipo + tamanho + md5 (sem mtime/mode: cópias via FTP não preservam carimbos)."""
    import hashlib
    out: dict = {}
    for r, dirs, files in os.walk(raiz):
        for nome in dirs:
            out[os.path.relpath(os.path.join(r, nome), raiz)] = ["dir"]
        for nome in files:
            p = os.path.join(r, nome)
            with open(p, "rb") as f:
                out[os.path.relpath(p, raiz)] = ["file", os.path.getsize(p),
                                                 hashlib.md5(f.read()).hexdigest()]
    return out


def _porta_livre() -> int:
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.bind(("127.0.0.1", 0))
    porta = s.getsockname()[1]
    s.close()
    return porta


def _espera_ftp(porta: int, timeout: float = 8.0) -> bool:
    """Aguarda o banner 220 do mini servidor FTP de teste."""
    fim = time.time() + timeout
    while time.time() < fim:
        try:
            with socket.create_connection(("127.0.0.1", porta), timeout=1.5) as s:
                s.settimeout(1.5)
                if s.recv(128).startswith(b"220"):
                    return True
        except OSError:
            time.sleep(0.15)
    return False


def secao_ftp(porta: int, cookie: str, ftp_porta: int, work: Path) -> dict:
    """Mesma sequência de operações sobre um mount FTP; devolve respostas normalizadas."""
    FTP_DESTINO = str(work / "paridade-ftp-destino")
    FTP_ORIGEM = str(work / "paridade-ftp-origem")
    r: dict = {campo: None for campo in FTP_CAMPOS}
    q = urllib.parse.quote

    def espera_terminal(jid: str, timeout: float = 30.0):
        if not jid:
            return None
        fim = time.time() + timeout
        while time.time() < fim:
            _, data = req(porta, "/api/transfers", cookie)
            for j in data.get("jobs", []):
                if j.get("id") == jid and j.get("status") in ("done", "error", "cancelled"):
                    return j
            time.sleep(0.08)
        return None

    # a. cria o mount FTP (o id real vem da resposta — pode ganhar sufixo -2/-3)
    st_c, r_c = req(porta, "/api/files/mounts", cookie, "POST",
                    {"kind": "ftp", "name": "Paridade FTP", "host": "127.0.0.1",
                     "port": ftp_porta, "username": "teste", "password": "teste",
                     "base_path": "/"})
    mount = r_c.get("mount") if isinstance(r_c, dict) else None
    mount_id = (mount or {}).get("id") or ""

    def uri(caminho: str = "/") -> str:
        return f"ftp://{mount_id}{caminho}"

    r["mount_create"] = [st_c, _nub_mount(mount, mount_id)]
    try:
        # b. o mount aparece na listagem com mounted=True
        st_l, r_l = req(porta, "/api/files/mounts", cookie)
        teste = next((m for m in r_l.get("mounts", []) if m.get("id") == mount_id), None)
        r["mounts_list"] = [st_l, _nub_mount(teste, mount_id)]

        # c. listagem vazia da raiz remota
        st_li, r_li = req(porta, f"/api/files/list?path={q(uri('/'))}", cookie)
        r["list_vazia"] = [st_li, _nub_uri(sem_volatile(r_li), mount_id)]

        # d. mkdir remoto
        st_d, r_d = req(porta, "/api/files/mkdir", cookie, "POST", {"path": uri("/"), "name": "docs"})
        r["mkdir"] = [st_d, _nub_uri(r_d, mount_id)]

        # e. upload remoto (multipart)
        st_u, body_u, _ = req_multipart(porta, f"/api/files/upload?path={q(uri('/docs'))}",
                                        cookie, FTP_ARQUIVO, FTP_CONTEUDO)
        try:
            body_u = json.loads(body_u.decode())
        except Exception:
            pass
        r["upload"] = [st_u, _nub_uri(body_u, mount_id)]

        # f. listagem de /docs
        st_f, r_f = req(porta, f"/api/files/list?path={q(uri('/docs'))}", cookie)
        r["list_docs"] = [st_f, _nub_uri(sem_volatile(r_f), mount_id)]

        # g. download e view do arquivo remoto
        st_dl, dl, hdrs = req_raw(porta, f"/api/files/download?path={q(uri(f'/docs/{FTP_ARQUIVO}'))}", cookie)
        r["download"] = [st_dl, dl, hdrs.get("Content-Disposition", ""), hdrs.get("Content-Type", "")]
        st_v, vw, vhdrs = req_raw(porta, f"/api/files/view?path={q(uri(f'/docs/{FTP_ARQUIVO}'))}", cookie)
        r["view"] = [st_v, vw, vhdrs.get("Content-Disposition", ""), vhdrs.get("Content-Type", "")]

        # h. rename remoto
        st_h, r_h = req(porta, "/api/files/rename", cookie, "POST",
                        {"path": uri(f"/docs/{FTP_ARQUIVO}"), "new_name": FTP_RENOMEADO})
        r["rename"] = [st_h, _nub_uri(r_h, mount_id)]

        # i. delete do arquivo e depois da pasta remota
        st_da, r_da = req(porta, "/api/files/delete", cookie, "POST", {"path": uri(f"/docs/{FTP_RENOMEADO}")})
        r["delete_arq"] = [st_da, r_da]
        st_dd, r_dd = req(porta, "/api/files/delete", cookie, "POST", {"path": uri("/docs")})
        r["delete_docs"] = [st_dd, r_dd]

        # re-seed determinístico para as transferências (docs/ com um binário)
        req(porta, "/api/files/mkdir", cookie, "POST", {"path": uri("/"), "name": "docs"})
        req_multipart(porta, f"/api/files/upload?path={q(uri('/docs'))}",
                      cookie, FTP_BINARIO, FTP_CONTEUDO_BIN)

        # j. transferência FTP → local (copy recursiva da pasta docs)
        shutil.rmtree(FTP_DESTINO, ignore_errors=True)
        os.makedirs(FTP_DESTINO)
        st_j, r_j = req(porta, "/api/transfers", cookie, "POST",
                        {"op": "copy", "sources": [uri("/docs")], "dst_dir": FTP_DESTINO})
        job_j = espera_terminal((r_j.get("job") or {}).get("id", ""))
        r["xfer_ftp_para_local_job"] = _nub_uri(_nub_job(job_j), mount_id) if job_j else None
        r["xfer_ftp_para_local_arvore"] = _arvore_simples(FTP_DESTINO)

        # k. transferência local → FTP (copy da pasta de origem)
        shutil.rmtree(FTP_ORIGEM, ignore_errors=True)
        os.makedirs(f"{FTP_ORIGEM}/sub")
        with open(f"{FTP_ORIGEM}/notas.txt", "wb") as f:
            f.write(b"notas locais\n")
        with open(f"{FTP_ORIGEM}/sub/blob.bin", "wb") as f:
            f.write(FTP_CONTEUDO_BIN)
        st_k, r_k = req(porta, "/api/transfers", cookie, "POST",
                        {"op": "copy", "sources": [FTP_ORIGEM], "dst_dir": uri("/")})
        job_k = espera_terminal((r_k.get("job") or {}).get("id", ""))
        r["xfer_local_para_ftp_job"] = _nub_uri(_nub_job(job_k), mount_id) if job_k else None
        st_kl, r_kl = req(porta, f"/api/files/list?path={q(uri('/paridade-ftp-origem/sub'))}", cookie)
        r["xfer_local_para_ftp_list"] = [st_kl, _nub_uri(sem_volatile(r_kl), mount_id)]
        st_kb, kb, _ = req_raw(porta, f"/api/files/download?path={q(uri('/paridade-ftp-origem/sub/blob.bin'))}", cookie)
        import hashlib
        r["xfer_local_para_ftp_bytes"] = [st_kb, hashlib.md5(kb).hexdigest()]

        # l. remove o mount
        st_del, r_del = req(porta, f"/api/files/mounts/{mount_id}", cookie, "DELETE")
        r["mount_delete"] = [st_del, r_del]
    finally:
        if mount_id:  # limpeza à prova de falhas (não afeta a comparação)
            req(porta, f"/api/files/mounts/{mount_id}", cookie, "DELETE")
    return r


def req(porta: int, path: str, cookie: str | None = None, method: str = "GET", body: dict | None = None):
    r = urllib.request.Request(f"http://127.0.0.1:{porta}{path}", method=method)
    if cookie:
        r.add_header("Cookie", cookie)
    data = None
    if body is not None:
        data = json.dumps(body).encode()
        r.add_header("Content-Type", "application/json")
    try:
        with urllib.request.urlopen(r, data=data, timeout=10) as resp:
            return resp.status, json.loads(resp.read().decode())
    except urllib.error.HTTPError as exc:
        try:
            return exc.code, json.loads(exc.read().decode())
        except Exception:
            return exc.code, {}


def req_headers(porta: int, path: str, cookie: str | None = None) -> dict:
    """Cabeçalhos que fazem parte do contrato (segurança, cache, tipo)."""
    campos = ("content-security-policy", "x-content-type-options", "x-frame-options",
              "referrer-policy", "cache-control", "content-type")
    r = urllib.request.Request(f"http://127.0.0.1:{porta}{path}")
    if cookie:
        r.add_header("Cookie", cookie)
    try:
        with urllib.request.urlopen(r, timeout=10) as resp:
            return {k: resp.headers.get(k) for k in campos}
    except urllib.error.HTTPError as exc:
        return {k: exc.headers.get(k) for k in campos}


def req_erro(porta: int, path: str, method: str = "GET") -> list:
    """Resposta crua (sem assumir JSON): status, Content-Type, Allow e corpo."""
    import http.client

    c = http.client.HTTPConnection("127.0.0.1", porta, timeout=10)
    try:
        c.request(method, path)
        r = c.getresponse()
        corpo = r.read().decode("utf-8", "replace")
        return [r.status, r.getheader("Content-Type"), r.getheader("Allow"), corpo]
    finally:
        c.close()


def secao_roteamento(porta: int) -> dict:
    """Erros de roteamento do Starlette/FastAPI: 404 JSON de arquivo/rota
    inexistente e 405 JSON com Allow GET, HEAD (o mount estático sempre
    oferece GET/HEAD). Também cobre entrega de estáticos e HEAD."""
    casos = [
        ("GET", "/naoexiste.txt"),
        ("GET", "/api/naoexiste"),
        ("POST", "/api/naoexiste"),
        ("PUT", "/api/naoexiste"),
        ("DELETE", "/api/naoexiste"),
        ("PATCH", "/api/naoexiste"),
        ("OPTIONS", "/api/naoexiste"),
        ("GET", "/api/login"),
        ("POST", "/api/system"),
        ("DELETE", "/api/system"),
        ("PUT", "/api/settings"),
        ("PATCH", "/api/settings"),
        ("GET", "/css/style.css"),
        ("GET", "/js/app.js"),
        ("POST", "/js/app.js"),
        ("HEAD", "/naoexiste.txt"),
        ("HEAD", "/"),
        ("HEAD", "/js/app.js"),
        ("GET", "/ws/terminal"),
        ("GET", "/ws/metrics"),
        ("POST", "/ws/terminal"),
        ("POST", "/ws/metrics"),
    ]
    return {f"{m} {p}": req_erro(porta, p, m) for m, p in casos}


def login(porta: int) -> str:
    status, body = req(porta, "/api/login", method="POST", body={"username": "dev", "password": "dev"})
    assert status == 200, f"login {porta}: {status} {body}"
    conn = urllib.request.Request(f"http://127.0.0.1:{porta}/api/login", method="POST")
    # pega o cookie do Set-Cookie via resposta crua
    import http.client
    c = http.client.HTTPConnection("127.0.0.1", porta, timeout=10)
    c.request("POST", "/api/login", json.dumps({"username": "dev", "password": "dev"}),
              {"Content-Type": "application/json"})
    resp = c.getresponse()
    raw = resp.getheader("Set-Cookie") or ""
    cookie = raw.split(";")[0]
    c.close()
    return cookie


def _tls_context():
    """Contexto que aceita o certificado autoassinado do teste."""
    ctx = ssl.create_default_context()
    ctx.check_hostname = False
    ctx.verify_mode = ssl.CERT_NONE
    return ctx


def req_tls(porta: int, path: str, cookie: str | None = None,
            method: str = "GET", body: dict | None = None):
    """Mesmo contrato de `req`, mas via HTTPS (certificado de teste)."""
    import http.client

    c = http.client.HTTPSConnection("127.0.0.1", porta, timeout=10, context=_tls_context())
    headers = {}
    data = None
    if cookie:
        headers["Cookie"] = cookie
    if body is not None:
        data = json.dumps(body).encode()
        headers["Content-Type"] = "application/json"
    try:
        c.request(method, path, body=data, headers=headers)
        resp = c.getresponse()
        raw = resp.read()
        status = resp.status
        set_cookie = resp.getheader("Set-Cookie") or ""
    finally:
        c.close()
    try:
        return status, json.loads(raw.decode())
    except Exception:
        return status, raw


def login_tls(porta: int) -> tuple[str, str]:
    """Login via HTTPS; devolve (cookie, Set-Cookie completo)."""
    import http.client

    c = http.client.HTTPSConnection("127.0.0.1", porta, timeout=10, context=_tls_context())
    try:
        c.request("POST", "/api/login", json.dumps({"username": "dev", "password": "dev"}),
                  {"Content-Type": "application/json"})
        resp = c.getresponse()
        resp.read()
        set_cookie = resp.getheader("Set-Cookie") or ""
    finally:
        c.close()
    return set_cookie.split(";")[0], set_cookie


def _espera_https(porta: int, timeout: float = 60.0) -> bool:
    fim = time.time() + timeout
    while time.time() < fim:
        try:
            status, _ = req_tls(porta, "/")
            if status:
                return True
        except (OSError, ssl.SSLError):
            time.sleep(0.2)
    return False


def _espera_porta(porta: int, timeout: float = 60.0) -> bool:
    """Espera o backend aceitar TCP (subida fria do uvicorn pode passar de 3 s)."""
    fim = time.time() + timeout
    while time.time() < fim:
        try:
            with socket.create_connection(("127.0.0.1", porta), timeout=0.5):
                return True
        except OSError:
            time.sleep(0.15)
    return False


def checar(nome: str, cond: bool, detalhe: str = "") -> None:
    global CHECAGENS
    CHECAGENS += 1
    marca = "✅" if cond else "❌"
    print(f"{marca} {nome}" + (f" — {detalhe}" if detalhe and not cond else ""))
    if not cond:
        FALHAS.append(nome)


def normaliza_history(data: dict) -> list:
    """Remove o ponto do período corrente em qualquer agrupamento — ele recebe
    integração ao vivo em cada servidor (consumos medidos divergem por design)."""
    points = list(data["points"])
    if points:
        points.pop()  # último ponto sempre cobre "agora" (baldes são cronológicos)
    return points


def normaliza_profile(data: dict) -> list:
    hora_atual = time.localtime().tm_hour
    return [r for r in data["rows"] if r["hour"] != hora_atual]


def normaliza_pico(data: dict):
    """Pico considerando só horas fechadas (a hora em curso integra ao vivo)."""
    hora_atual = time.localtime().tm_hour
    rows = [r for r in data.get("rows", []) if r.get("hour") != hora_atual]
    return max(rows, key=lambda r: r.get("cost_avg", 0.0)) if rows else None


def _ws_frame(sock, opcode: int, payload: bytes) -> None:
    """Envia um frame mascarado (cliente → servidor)."""
    mask = os.urandom(4)
    mascarado = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
    n = len(payload)
    if n < 126:
        cab = struct.pack("!BB", 0x80 | opcode, 0x80 | n)
    elif n < 65536:
        cab = struct.pack("!BBH", 0x80 | opcode, 0x80 | 126, n)
    else:
        cab = struct.pack("!BBQ", 0x80 | opcode, 0x80 | 127, n)
    sock.sendall(cab + mask + mascarado)


def _ws_abrir(porta: int, cookie: str | None = None, timeout: float = 8.0,
              tls: bool = False, path: str = "/ws/terminal"):
    """Handshake do WebSocket (`/ws/terminal` ou `/ws/metrics`); devolve
    (socket, status HTTP)."""
    sock = socket.create_connection(("127.0.0.1", porta), timeout=timeout)
    if tls:
        sock = _tls_context().wrap_socket(sock, server_hostname="127.0.0.1")
    chave = base64.b64encode(os.urandom(16)).decode()
    linhas = [
        f"GET {path} HTTP/1.1",
        f"Host: 127.0.0.1:{porta}",
        "Upgrade: websocket",
        "Connection: Upgrade",
        f"Sec-WebSocket-Key: {chave}",
        "Sec-WebSocket-Version: 13",
    ]
    if cookie:
        linhas.append(f"Cookie: {cookie}")
    sock.sendall(("\r\n".join(linhas) + "\r\n\r\n").encode())
    buf = b""
    # Lê o handshake byte a byte: um recv(4096) pode consumir o primeiro frame
    # WebSocket que o servidor enviou junto dos cabeçalhos (ex.: `hello`).
    while b"\r\n\r\n" not in buf:
        dados = sock.recv(1)
        if not dados:
            break
        buf += dados
    try:
        status = int(buf.split(b" ", 2)[1])
    except (IndexError, ValueError):
        status = 0
    return sock, status


def _ws_receber_frame(sock):
    def ler(n: int) -> bytes:
        buf = b""
        while len(buf) < n:
            dados = sock.recv(n - len(buf))
            if not dados:
                raise EOFError
            buf += dados
        return buf

    h = ler(2)
    opcode = h[0] & 0x0F
    fin = bool(h[0] & 0x80)
    mascarado = bool(h[1] & 0x80)
    n = h[1] & 0x7F
    if n == 126:
        n = struct.unpack("!H", ler(2))[0]
    elif n == 127:
        n = struct.unpack("!Q", ler(8))[0]
    mask = ler(4) if mascarado else None
    payload = ler(n) if n else b""
    if mask:
        payload = bytes(c ^ mask[i % 4] for i, c in enumerate(payload))
    return fin, opcode, payload


def _ws_ler_json(sock):
    """Lê até um frame de texto completo; responde ping; None no close."""
    partes = b""
    while True:
        fin, opcode, payload = _ws_receber_frame(sock)
        if opcode == 0x8:  # close
            return None
        if opcode == 0x9:  # ping → pong
            _ws_frame(sock, 0xA, payload)
            continue
        if opcode in (0x1, 0x0):  # texto / continuação
            partes += payload
            if fin:
                return json.loads(partes.decode("utf-8", "replace"))
        # pong/binário ignorados


def secao_terminal(porta: int, cookie: str, tls: bool = False) -> dict:
    """Contrato do /ws/terminal sem depender do shell real:
    - usuário inexistente (dev) → mesma mensagem `err` do Python;
    - sem sessão → handshake rejeitado com 403 (close antes do accept)."""
    import pwd

    try:
        pwd.getpwnam("dev")
        dev_existe = True
    except KeyError:
        dev_existe = False

    r: dict = {"dev_existe": dev_existe}
    sock, status = _ws_abrir(porta, cookie, tls=tls)
    r["handshake_usuario"] = status
    msg = None
    if status == 101:
        try:
            sock.settimeout(8.0)
            msg = _ws_ler_json(sock)
        except Exception as exc:  # noqa: BLE001
            msg = {"excecao": type(exc).__name__}
    sock.close()
    # Normaliza: se o usuário existir, o primeiro frame é saída do shell
    # (varia por prompt/PS1) — comparamos só a "forma".
    if isinstance(msg, dict) and msg.get("t") == "d":
        r["erro_usuario"] = {"t": "shell"}
    else:
        r["erro_usuario"] = msg

    sock2, status2 = _ws_abrir(porta, None, tls=tls)
    sock2.close()
    r["sem_sessao"] = status2
    return r


def secao_media(porta: int, cookie: str, base: str) -> dict:
    """Recurso beta LTO/CD-DVD: gate, inventário com fixture e erros de
    validação determinísticos (sem exigir hardware)."""
    r: dict = {}
    # Gate desligado nas configurações semeadas: 403 com a mesma mensagem.
    r["gate_devices"] = req(porta, "/api/media/devices", cookie)
    r["gate_jobs"] = req(porta, "/api/media/jobs", cookie)
    req(porta, "/api/settings", cookie, "POST", {"beta_media_drives": True})
    r["devices"] = req(porta, "/api/media/devices", cookie)
    r["jobs_vazio"] = req(porta, "/api/media/jobs", cookie)
    r["detail_404"] = req(porta, "/api/media/jobs/naoexiste", cookie)
    r["cancel_404"] = req(porta, "/api/media/jobs/naoexiste/cancel", cookie, "POST")

    os.makedirs(base, exist_ok=True)
    casos = [
        ("lto_status_device_invalido", "/api/media/lto/control",
         {"device": "/dev/sda", "action": "status"}),
        ("lto_status_dispositivo", "/api/media/lto/control",
         {"device": "/dev/nst0", "action": "status"}),
        ("lto_acao_invalida", "/api/media/lto/control",
         {"device": "/dev/nst0", "action": "xpto"}),
        ("lto_list_device_invalido", "/api/media/lto/list", {"device": "/dev/sda"}),
        ("lto_list_block_zero", "/api/media/lto/list",
         {"device": "/dev/nst0", "block_factor": 0}),
        ("lto_list_block_bool", "/api/media/lto/list",
         {"device": "/dev/nst0", "block_factor": True}),
        ("lto_read_dst_inexistente", "/api/media/lto/read",
         {"device": "/dev/nst0", "dst_dir": "/nao/existe/cobaltdeck"}),
        ("lto_read_member_inseguro", "/api/media/lto/read",
         {"device": "/dev/nst0", "dst_dir": base, "members": ["../fora"]}),
        ("lto_write_modo_invalido", "/api/media/lto/write",
         {"device": "/dev/nst0", "sources": [], "mode": "xpto"}),
        ("lto_write_sem_fontes", "/api/media/lto/write",
         {"device": "/dev/nst0", "sources": []}),
        ("optical_device_invalido", "/api/media/optical/control",
         {"device": "/dev/nvme0n1", "action": "eject"}),
        ("optical_acao_invalida", "/api/media/optical/control",
         {"device": "/dev/sr0", "action": "xpto"}),
        ("read_iso_device_invalido", "/api/media/optical/read_iso",
         {"device": "/dev/sda", "dst_dir": base}),
        ("read_iso_nome_invalido", "/api/media/optical/read_iso",
         {"device": "/dev/sr0", "dst_dir": base, "filename": "a/b.iso"}),
        ("write_iso_device_invalido", "/api/media/optical/write_iso",
         {"device": "/dev/sda", "iso_path": "/x.iso"}),
        ("write_iso_speed_invalida", "/api/media/optical/write_iso",
         {"device": "/dev/sr0", "iso_path": "/x.iso", "speed": 0}),
        ("write_iso_arquivo_ausente", "/api/media/optical/write_iso",
         {"device": "/dev/sr0", "iso_path": f"{base}/nao.iso"}),
        ("write_files_sem_fontes", "/api/media/optical/write_files",
         {"device": "/dev/sr0", "sources": []}),
        ("write_files_speed_invalida", "/api/media/optical/write_files",
         {"device": "/dev/sr0", "sources": [], "speed": 65}),
    ]
    for nome, caminho, corpo in casos:
        r[nome] = req(porta, caminho, cookie, "POST", corpo)

    # `block_factor: true` é aceito e cria um job real: o snapshot é volátil
    # (id, carimbos, status queued→running e logs do worker). Comparamos só o
    # contrato estável do enfileiramento — em especial `block_factor: 1`,
    # resultado da coerção lax do Pydantic (`true→1`).
    st_bool, corpo_bool = r["lto_list_block_bool"]
    job_bool = corpo_bool.get("job", {}) if isinstance(corpo_bool, dict) else {}
    r["lto_list_block_bool"] = [st_bool, {
        k: job_bool.get(k) for k in ("kind", "device", "label", "user", "params")
    }]

    r["clear"] = req(porta, "/api/media/jobs", cookie, "DELETE")
    return r


def secao_ui(porta: int) -> dict:
    """Todo o frontend servido byte a byte: arquivos, tipos e HEAD."""
    import hashlib

    def bruto(path: str, method: str = "GET"):
        import http.client

        c = http.client.HTTPConnection("127.0.0.1", porta, timeout=15)
        try:
            c.request(method, path)
            r = c.getresponse()
            corpo = r.read()
            return [r.status, r.getheader("Content-Type"), len(corpo), hashlib.sha256(corpo).hexdigest()]
        finally:
            c.close()

    raiz = RAIZ / "static"
    r: dict = {}
    for p in sorted(raiz.rglob("*")):
        if not p.is_file():
            continue
        rel = "/" + p.relative_to(raiz).as_posix()
        r[rel] = [bruto(rel), bruto(rel, "HEAD")]
    r["/"] = bruto("/")
    r["/index.html"] = bruto("/index.html")
    return r


def secao_ui_refs(porta: int) -> dict:
    """Todo recurso local referenciado pelo HTML carrega (status 200)."""
    import http.client
    import re

    c = http.client.HTTPConnection("127.0.0.1", porta, timeout=10)
    try:
        c.request("GET", "/")
        html = c.getresponse().read().decode("utf-8", "replace")
    finally:
        c.close()
    refs = sorted(set(re.findall(r'(?:src|href)="([^"]+)"', html)))
    locais = [
        x for x in refs
        if not x.startswith(("http://", "https://", "//", "#", "data:", "mailto:", "ws:", "wss:"))
    ]
    out = {}
    for ref in locais:
        c = http.client.HTTPConnection("127.0.0.1", porta, timeout=10)
        try:
            c.request("GET", ref)
            out[ref] = c.getresponse().status
        finally:
            c.close()
    return out


def secao_processos(porta: int, cookie: str) -> dict:
    """Linhas de /api/processes e invariantes contra o /proc real.

    O sysinfo lista threads como processos; o psutil lista só processos. Este
    teste falha se algum PID não existir em /proc, se cmd/user vierem vazios
    ou se a contagem de threads divergir de `/proc/<pid>/status`.
    """
    rows = req(porta, "/api/processes?sort=cpu&limit=200", cookie)[1].get("rows", [])
    por_pid = {r["pid"]: r for r in rows}

    def threads_proc(pid: int):
        try:
            with open(f"/proc/{pid}/status", encoding="utf-8", errors="replace") as f:
                for linha in f:
                    if linha.startswith("Threads:"):
                        return int(linha.split()[1])
        except OSError:
            return None
        return None

    divergentes, exatos, lidos = [], 0, 0
    for pid, r in por_pid.items():
        real = threads_proc(pid)
        if real is None:
            continue
        lidos += 1
        if r.get("threads") == real:
            exatos += 1
        elif abs(r.get("threads", 0) - real) > 1:
            divergentes.append((pid, r.get("threads"), real))
    return {
        "linhas": por_pid,
        "nao_sao_processos": sorted(p for p in por_pid if not os.path.isdir(f"/proc/{p}")),
        "sem_cmd": sorted(p for p, r in por_pid.items() if not r.get("cmd")),
        "sem_usuario": sorted(p for p, r in por_pid.items() if r.get("user") in ("", "?")),
        "threads_invalidas": sorted(
            p for p, r in por_pid.items()
            if not isinstance(r.get("threads"), int) or r["threads"] < 1
        ),
        "threads_fora_do_proc": divergentes,
        "threads_exatos_pct": exatos / max(1, lidos),
    }


def secao_arquivos_extra(porta: int, cookie: str, base: str) -> dict:
    """`/api/files/copy` e `/api/files/move` pela ponte HTTP (sucesso + erro).

    Diferente de `/api/transfers`, estes endpoints devolvem o job SEM o
    envelope `{"job": ...}` (como no Python) — o id vem direto na raiz.
    """
    def espera(jid: str, timeout: float = 30.0):
        if not jid:
            return None
        fim = time.time() + timeout
        while time.time() < fim:
            _, data = req(porta, "/api/transfers", cookie)
            for j in data.get("jobs", []):
                if j.get("id") == jid and j.get("status") in ("done", "error", "cancelled"):
                    return j
            time.sleep(0.08)
        return None

    def job_id(resposta: dict) -> str:
        return (resposta.get("job") or resposta).get("id") or ""

    r: dict = {}
    shutil.rmtree(base, ignore_errors=True)
    os.makedirs(f"{base}/origem/sub")
    open(f"{base}/origem/a.txt", "wb").write(b"alpha\n")
    open(f"{base}/origem/sub/b.bin", "wb").write(b"beta" * 1000)
    # mtime fixo: cada backend recria os arquivos em instantes diferentes e a
    # cópia preserva mtime (copystat), então a árvore só é comparável assim.
    for caminho in (f"{base}/origem/a.txt", f"{base}/origem/sub/b.bin"):
        os.utime(caminho, (1600000000, 1600000000))
    os.makedirs(f"{base}/dst")
    st, body = req(porta, "/api/files/copy", cookie, "POST",
                   {"src": f"{base}/origem", "dst_dir": f"{base}/dst"})
    job = espera(job_id(body))
    r["copy"] = [st, _nub_job(job) if job else None, _arvore(f"{base}/dst")]

    os.makedirs(f"{base}/mover")
    open(f"{base}/mover/x.txt", "wb").write(b"x\n")
    os.utime(f"{base}/mover/x.txt", (1600000001, 1600000001))
    os.makedirs(f"{base}/mover_dst")
    st2, body2 = req(porta, "/api/files/move", cookie, "POST",
                     {"src": f"{base}/mover", "dst_dir": f"{base}/mover_dst"})
    job2 = espera(job_id(body2))
    r["move"] = [st2, _nub_job(job2) if job2 else None, _arvore(f"{base}/mover_dst"),
                 os.path.exists(f"{base}/mover")]

    st3, body3 = req(porta, "/api/files/copy", cookie, "POST",
                     {"src": f"{base}/fantasma", "dst_dir": f"{base}/dst"})
    job3 = espera(job_id(body3))
    r["copy_inexistente"] = [st3, _nub_job(job3) if job3 else None]
    return r


def secao_config_extra(porta: int, cookie: str) -> dict:
    """POST de settings válido persiste; parâmetros inválidos dão 422 idêntico."""
    r: dict = {}
    patch = {
        "power_idle_w": 21.5, "power_max_w": 77.5, "resolve_dns": False,
        "beta_media_drives": False, "energy_price_per_kwh": 0.99,
        "energy_currency": "US$",
    }
    r["post"] = req(porta, "/api/settings", cookie, "POST", patch)
    r["get"] = req(porta, "/api/settings", cookie)[1]["settings"]
    casos = [
        "/api/processes?sort=xpto",
        "/api/processes?limit=0",
        "/api/processes?limit=201",
        "/api/processes?limit=abc",
        "/api/network/processes?local=xpto",
        "/api/files/download",
        "/api/files/view",
        "/api/energy/history?days=-1",
        "/api/energy/profile?days=-1",
    ]
    r["erros"] = {p: req(porta, p, cookie) for p in casos}
    return r


def _shape(v):
    """Assinatura recursiva de tipos (ignora valores voláteis)."""
    if isinstance(v, dict):
        return {k: _shape(x) for k, x in sorted(v.items())}
    if isinstance(v, list):
        return [_shape(v[0])] if v else []
    if isinstance(v, bool):
        return "bool"
    if isinstance(v, (int, float)):
        return "number"
    if isinstance(v, str):
        return "str"
    if v is None:
        return "null"
    return type(v).__name__


def secao_ws_metrics(porta: int, cookie: str) -> dict:
    """Protocolo do /ws/metrics: hello (sistema idêntico) e sample (forma)."""
    r: dict = {}
    sock, status = _ws_abrir(porta, cookie, path="/ws/metrics")
    r["handshake"] = status
    hello = sample = None
    if status == 101:
        try:
            sock.settimeout(10.0)
            hello = _ws_ler_json(sock)
            # o amostrador publica a cada ~1 s; lê pelo menos um sample
            for _ in range(3):
                msg = _ws_ler_json(sock)
                if msg is None:
                    break
                if isinstance(msg, dict) and msg.get("type") == "sample":
                    sample = msg
                    break
        except Exception as exc:  # noqa: BLE001
            r["excecao"] = type(exc).__name__
    sock.close()
    if isinstance(hello, dict):
        r["hello_tipo"] = hello.get("type")
        r["hello_chaves"] = sorted(hello)
        r["hello_sistema"] = hello.get("system")
        r["hello_sistema_forma"] = _shape(hello.get("system"))
        hist = hello.get("history")
        r["history_len_positiva"] = isinstance(hist, list) and len(hist) > 0
        r["history_forma"] = _shape(hist)
    if isinstance(sample, dict):
        r["sample"] = _shape(sample)
    sock2, status2 = _ws_abrir(porta, None, path="/ws/metrics")
    sock2.close()
    r["sem_sessao"] = status2
    return r


def secao_corpos(porta: int, cookie: str) -> dict:
    """Validação de corpo no formato do FastAPI/Pydantic: `missing`,
    `string_type`, `float_parsing`, `bool_parsing`/`bool_type`, `int_parsing`,
    `int_from_float`, `list_type`, `model_attributes_type` e `json_invalid`
    (mensagens e posições do decoder do CPython)."""
    casos = [
        ("login vazio", "/api/login", {}),
        ("login sem senha", "/api/login", {"username": "dev"}),
        ("login user null", "/api/login", {"username": None, "password": "x"}),
        ("login user int", "/api/login", {"username": 1, "password": "dev"}),
        ("login corpo null", "/api/login", None),
        ("login corpo vazio", "/api/login", b""),
        ("login lista", "/api/login", [1]),
        ("login numero", "/api/login", b"5"),
        ("json objeto aberto", "/api/login", b"{"),
        ("json [1,", "/api/login", b"[1,"),
        ("json abc", "/api/login", b"abc"),
        ("json unterm", "/api/login", b'"unterminated'),
        ("json extra", "/api/login", b"{} extra"),
        ("json valor ausente", "/api/login", b'{"a":}'),
        ("json dois pontos", "/api/login", b'{"a" 1}'),
        ("json trailing comma", "/api/login", b'{"a":1,}'),
        ("json trailing array", "/api/login", b"[1,]"),
        ("json invalid escape", "/api/login", b'"\\q"'),
        ("json control char", "/api/login", b'"a\x01b"'),
        ("json uXXXX", "/api/login", b'"\\uZZZZ"'),
        ("login ok extra", "/api/login", {"username": "dev", "password": "dev", "x": 1}),
        ("settings float str", "/api/settings", {"power_idle_w": "abc"}),
        ("settings float bool", "/api/settings", {"power_idle_w": True}),
        ("settings float null", "/api/settings", {"power_idle_w": None}),
        ("settings float lista", "/api/settings", {"power_idle_w": []}),
        ("settings bool int1", "/api/settings", {"resolve_dns": 1}),
        ("settings bool int2", "/api/settings", {"resolve_dns": 2}),
        ("settings bool str ok", "/api/settings", {"resolve_dns": "true"}),
        ("settings bool str ruim", "/api/settings", {"resolve_dns": "talvez"}),
        ("settings str int", "/api/settings", {"energy_currency": 1}),
        ("settings float str num", "/api/settings", {"power_idle_w": "18.5"}),
        ("prefs int", "/api/preferences", {"accent": 1}),
        ("prefs null", "/api/preferences", {"accent": None}),
        ("mkdir vazio", "/api/files/mkdir", {}),
        ("mkdir so path", "/api/files/mkdir", {"path": "/tmp"}),
        ("mkdir name null", "/api/files/mkdir", {"path": "/tmp", "name": None}),
        ("mkdir path int", "/api/files/mkdir", {"path": 1, "name": "x"}),
        ("rename vazio", "/api/files/rename", {}),
        ("delete vazio", "/api/files/delete", {}),
        ("move vazio", "/api/files/move", {}),
        ("copy vazio", "/api/files/copy", {}),
        ("mount vazio", "/api/files/mounts", {}),
        ("mount name null", "/api/files/mounts", {"kind": "smb", "name": None, "host": "h"}),
        ("mount port str", "/api/files/mounts", {"kind": "smb", "host": "h", "port": "abc"}),
        ("mount port frac", "/api/files/mounts", {"kind": "smb", "host": "h", "port": 123.5}),
        ("mount base_path null", "/api/files/mounts", {"kind": "smb", "host": "h", "base_path": None}),
        ("mount tls str", "/api/files/mounts", {"kind": "smb", "host": "h", "tls": "sim"}),
        ("mount kind int", "/api/files/mounts", {"kind": 1}),
        ("transfer vazio", "/api/transfers", {}),
        ("transfer sources str", "/api/transfers", {"op": "copy", "sources": "x", "dst_dir": "/tmp"}),
        ("transfer sources null", "/api/transfers", {"op": "copy", "sources": None, "dst_dir": "/tmp"}),
        ("transfer item null", "/api/transfers", {"op": "copy", "sources": [None], "dst_dir": "/tmp"}),
        ("transfer op null", "/api/transfers", {"op": None, "sources": [], "dst_dir": "/tmp"}),
        ("ipmi vazio", "/api/ipmi/fan", {}),
        ("ipmi mode int", "/api/ipmi/fan", {"mode": 1}),
        ("ipmi pct float frac", "/api/ipmi/fan", {"mode": "auto", "target_pct": 50.5}),
        ("ipmi pct str", "/api/ipmi/fan", {"mode": "auto", "target_pct": "50"}),
        ("lto control vazio", "/api/media/lto/control", {}),
        ("lto control device int", "/api/media/lto/control", {"device": 1, "action": "status"}),
        ("lto list rewind str", "/api/media/lto/list", {"device": "/dev/nst0", "rewind_first": "x"}),
        ("lto list rewind null", "/api/media/lto/list", {"device": "/dev/nst0", "rewind_first": None}),
        ("lto read members item null", "/api/media/lto/read",
         {"device": "/dev/nst0", "dst_dir": "/tmp", "members": [None]}),
        ("lto write mode null", "/api/media/lto/write", {"device": "/dev/nst0", "sources": [], "mode": None}),
        ("optical read filename null", "/api/media/optical/read_iso",
         {"device": "/dev/sr0", "dst_dir": "/tmp", "filename": None}),
        ("optical write eject str", "/api/media/optical/write_iso",
         {"device": "/dev/sr0", "iso_path": "/x.iso", "eject_after": "x"}),
        ("optical files volume null", "/api/media/optical/write_files",
         {"device": "/dev/sr0", "sources": [], "volume_label": None}),
        ("optical control vazio", "/api/media/optical/control", {}),
        ("list erro 200", "/api/files/list?path=/naoexiste-xyz", None, "GET"),
        ("list path vazio", "/api/files/list?path=", None, "GET"),
        ("download path vazio", "/api/files/download?path=", None, "GET"),
    ]

    def bruto(path: str, method: str, body):
        import http.client

        c = http.client.HTTPConnection("127.0.0.1", porta, timeout=15)
        h = {"Cookie": cookie, "Content-Type": "application/json"}
        data = None if body is None else (body if isinstance(body, (bytes, bytearray)) else json.dumps(body).encode())
        try:
            c.request(method, path, body=data, headers=h)
            r = c.getresponse()
            b = r.read()
            try:
                parsed = json.loads(b.decode())
            except Exception:
                parsed = b.decode("utf-8", "replace")
            return [r.status, parsed]
        finally:
            c.close()

    r: dict = {}
    for caso in casos:
        nome, path, body = caso[0], caso[1], caso[2]
        method = caso[3] if len(caso) > 3 else "POST"
        resposta = bruto(path, method, body)
        if nome == "list path vazio":
            # Lista a raiz: as entradas de /proc mudam entre as duas chamadas
            # (processos nascem/morrem). Compara só o envelope + metadados.
            dados = resposta[1] if isinstance(resposta[1], dict) else {}
            resposta = [resposta[0], sorted(dados),
                        dados.get("path"), dados.get("parent"),
                        dados.get("remote"), isinstance(dados.get("entries"), list)]
        r[nome] = resposta
    return r


def _tls_headers(porta: int, path: str):
    """GET via HTTPS devolvendo só (status, Content-Type)."""
    import http.client

    c = http.client.HTTPSConnection("127.0.0.1", porta, timeout=10, context=_tls_context())
    try:
        c.request("GET", path)
        resp = c.getresponse()
        resp.read()
        return resp.status, resp.getheader("Content-Type")
    finally:
        c.close()


def secao_tls(porta: int) -> dict:
    """Com PANEL_TLS_CERT/KEY válidos: HTTPS e WSS nos dois backends."""
    r: dict = {}
    r["me_sem_sessao"] = req_tls(porta, "/api/me")
    cookie, set_cookie = login_tls(porta)
    # O Python marca `secure` porque request.url.scheme == "https"; o Rust usa
    # o mesmo critério para a flag `tls` do servidor.
    r["cookie_secure"] = "secure" in set_cookie.lower()
    r["cookie_nome_ok"] = cookie.startswith("painel_session=") and len(cookie) > len("painel_session=")
    r["me"] = req_tls(porta, "/api/me", cookie)
    r["index"] = list(_tls_headers(porta, "/"))
    r["terminal"] = secao_terminal(porta, cookie, tls=True)
    return r


def parar(proc: subprocess.Popen) -> None:
    proc.terminate()
    try:
        proc.wait(timeout=10)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()


def main() -> int:
    with tempfile.TemporaryDirectory(prefix="cobaltdeck-paridade-") as temp:
        return run(Path(temp))


def run(work: Path) -> int:
    PY_PORT, RS_PORT = _porta_livre(), _porta_livre()
    while RS_PORT == PY_PORT:
        RS_PORT = _porta_livre()
    py_dir = (work / "paridade-py")
    rs_dir = (work / "paridade-rust")
    for d in (py_dir, rs_dir):
        shutil.rmtree(d, ignore_errors=True)
        d.mkdir(parents=True)
        seed_energy(d)
        # Tarifa e preferência pré-configuradas (mesmos arquivos do Python)
        (d / "settings.json").write_text(json.dumps({
            "power_idle_w": 15.0, "power_max_w": 65.0, "resolve_dns": True,
            "beta_media_drives": False, "energy_price_per_kwh": 0.85, "energy_currency": "R$",
        }))
        (d / "users.json").write_text(json.dumps({"dev": {"accent": "#36d6c0"}}))
    fixture = (work / "paridade-mock-ipmi.json")
    fixture.write_text(json.dumps(MOCK_IPMI))
    disks_fixture = (work / "paridade-mock-disks.json")
    disks_fixture.write_text(json.dumps(MOCK_DISKS))
    media_fixture = (work / "paridade-mock-media.json")
    media_fixture.write_text(json.dumps({
        "tools": {"mt": True, "tar": True, "xorriso": True, "growisofs": False,
                  "wodim": False, "genisoimage": True, "eject": True,
                  "mount": True, "umount": True},
        "lto": [{"id": "st0", "device": "/dev/nst0", "model": "IBM ULT3580-HH7",
                 "status": {"online": True, "bot": True}}],
        "optical": [{"id": "sr0", "device": "/dev/sr0", "model": "HL-DT-ST DVDRAM",
                     "capabilities": ["CD-R", "DVD-R"],
                     "media": {"media_present": True, "media_type": "DVD-R",
                               "media_state": "blank"}}],
    }, ensure_ascii=False))

    env_comum = {
        **os.environ, "PANEL_DEV_AUTH": "dev:dev", "PANEL_HOST": "127.0.0.1",
        "PANEL_MOCK_IPMI": str(fixture), "PANEL_MOCK_DISKS": str(disks_fixture),
        "PANEL_MOCK_MEDIA": str(media_fixture),
        "PANEL_TLS_CERT": str(work / "sem-cert.pem"),
        "PANEL_TLS_KEY": str(work / "sem-key.pem"),
        "PANEL_MOUNT_ROOT": str(work / "mnt"),
        "PANEL_UPDATE_INTERVAL": "0",
        "PANEL_UPDATE_AUTO_APPLY": "0",
        "NO_PROXY": "127.0.0.1,localhost",
        "no_proxy": "127.0.0.1,localhost",
        # Independe do cwd do processo: o binário de release pode ter sido
        # compilado em outro caminho e o harness sempre valida este static/.
        "PANEL_STATIC_DIR": str(RAIZ / "static"),
    }
    configured_python = os.environ.get("PANEL_PYTHON", sys.executable)
    python_path = shutil.which(configured_python)
    if not python_path:
        sys.exit(f"Interpretador Python não encontrado: {configured_python}")
    py_bin = str(Path(python_path).absolute())
    rs_bin = Path(os.environ.get("PANEL_RUST_BIN", RAIZ / "rust" / "target" / "release" / "cobaltdeck")).absolute()
    if not os.access(rs_bin, os.X_OK):
        sys.exit(f"Compile o backend Rust ou indique o executável em PANEL_RUST_BIN: {rs_bin}")
    logs = [work / name for name in ("python.log", "rust.log")]
    with logs[0].open("wb") as py_log, logs[1].open("wb") as rs_log:
        py = subprocess.Popen(
            [py_bin, str(RAIZ / "run.py")],
            env={**env_comum, "PANEL_PORT": str(PY_PORT), "PANEL_DATA_DIR": str(py_dir)},
            cwd=work, stdout=py_log, stderr=subprocess.STDOUT,
        )
        try:
            rs = subprocess.Popen(
                [rs_bin],
                env={**env_comum, "PANEL_PORT": str(RS_PORT), "PANEL_DATA_DIR": str(rs_dir)},
                cwd=work, stdout=rs_log, stderr=subprocess.STDOUT,
            )
        except OSError:
            parar(py)
            raise
    try:
        # Espera os dois backends aceitarem conexões (subida fria varia).
        assert _espera_porta(PY_PORT), "backend Python não subiu"
        assert _espera_porta(RS_PORT), "backend Rust não subiu"
        py_ck, rs_ck = login(PY_PORT), login(RS_PORT)

        # 0. Contrato HTTP básico (espelha tests/test_api.py): 401 nos mesmos
        # endpoints protegidos e cabeçalhos de segurança/cache iguais.
        protegidos = [
            "/api/system", "/api/disks", "/api/processes", "/api/settings",
            "/api/network/processes", "/api/files/list", "/api/files/places",
            "/api/files/mounts", "/api/transfers",
        ]
        py_401s = [req(PY_PORT, p)[0] for p in protegidos]
        rs_401s = [req(RS_PORT, p)[0] for p in protegidos]
        checar("401 nos mesmos endpoints protegidos",
               py_401s == rs_401s == [401] * len(protegidos),
               f"py={py_401s} rs={rs_401s}")
        py_h = req_headers(PY_PORT, "/")
        rs_h = req_headers(RS_PORT, "/")
        checar("segurança: cabeçalhos do / idênticos", py_h == rs_h,
               f"\n  py={py_h}\n  rs={rs_h}")
        py_ha = req_headers(PY_PORT, "/api/system", py_ck)
        rs_ha = req_headers(RS_PORT, "/api/system", rs_ck)
        checar("segurança: cabeçalhos de /api idênticos", py_ha == rs_ha,
               f"\n  py={py_ha}\n  rs={rs_ha}")

        # 0b. Erros de roteamento e entrega de estáticos (Starlette/FastAPI).
        py_rt, rs_rt = secao_roteamento(PY_PORT), secao_roteamento(RS_PORT)
        for campo in py_rt:
            py_v, rs_v = py_rt[campo], rs_rt[campo]
            # Evita despejar corpos estáticos grandes no detalhe de falha.
            detalhe = (f"\n  py={str(py_v)[:300]}\n  rs={str(rs_v)[:300]}")
            checar(f"roteamento/{campo} idêntico", py_v == rs_v, detalhe)

        # 0c. Interface web: TODO o static/ é servido igual (bytes, tipo, HEAD).
        # O Rust não tem frontend próprio — serve o mesmo diretório; este teste
        # prova que a UI no navegador é idêntica à do backend Python.
        py_ui, rs_ui = secao_ui(PY_PORT), secao_ui(RS_PORT)
        for campo in py_ui:
            checar(f"ui/{campo} idêntico", py_ui[campo] == rs_ui[campo],
                   f"\n  py={py_ui[campo]}\n  rs={rs_ui[campo]}")
        py_refs, rs_refs = secao_ui_refs(PY_PORT), secao_ui_refs(RS_PORT)
        checar("ui: recursos do index.html carregam nos dois",
               py_refs == rs_refs and all(v == 200 for v in py_refs.values()),
               f"py={py_refs} rs={rs_refs}")

        # 1. /api/system — igualdade exata
        py_sys, rs_sys = req(PY_PORT, "/api/system", py_ck)[1], req(RS_PORT, "/api/system", rs_ck)[1]
        checar("/api/system idêntico", py_sys == rs_sys, f"\n  py={py_sys}\n  rs={rs_sys}")

        # 2. settings — igualdade exata
        py_st, rs_st = req(PY_PORT, "/api/settings", py_ck)[1], req(RS_PORT, "/api/settings", rs_ck)[1]
        checar("/api/settings idêntico", py_st["settings"] == rs_st["settings"],
               f"\n  py={py_st['settings']}\n  rs={rs_st['settings']}")

        # 3. preferências — igualdade exata
        py_pf, rs_pf = req(PY_PORT, "/api/preferences", py_ck)[1], req(RS_PORT, "/api/preferences", rs_ck)[1]
        checar("/api/preferences idêntico", py_pf == rs_pf, f"{py_pf} vs {rs_pf}")

        # POST de preferência e releitura
        req(PY_PORT, "/api/preferences", py_ck, "POST", {"accent": "#ff6b7a"})
        req(RS_PORT, "/api/preferences", rs_ck, "POST", {"accent": "#ff6b7a"})
        py_pf, rs_pf = req(PY_PORT, "/api/preferences", py_ck)[1], req(RS_PORT, "/api/preferences", rs_ck)[1]
        checar("POST /api/preferences idêntico", py_pf == rs_pf, f"{py_pf} vs {rs_pf}")

        # 4. energia — histórico por agrupamento
        for g, dias in (("day", 30), ("week", 90), ("month", 365), ("year", 1000)):
            py_h = normaliza_history(req(PY_PORT, f"/api/energy/history?grouping={g}&days={dias}", py_ck)[1])
            rs_h = normaliza_history(req(RS_PORT, f"/api/energy/history?grouping={g}&days={dias}", rs_ck)[1])
            checar(f"energy/history {g} idêntico", py_h == rs_h,
                   f"\n  py={json.dumps(py_h, ensure_ascii=False)[:400]}\n  rs={json.dumps(rs_h, ensure_ascii=False)[:400]}")

        # 5. perfil por hora (exceto a hora em curso)
        py_p = normaliza_profile(req(PY_PORT, "/api/energy/profile?days=30", py_ck)[1])
        rs_p = normaliza_profile(req(RS_PORT, "/api/energy/profile?days=30", rs_ck)[1])
        checar("energy/profile idêntico", py_p == rs_p)
        # pico coincide (dominado pelos dados semeados; ignora a hora em curso)
        py_peak = normaliza_pico(req(PY_PORT, "/api/energy/profile?days=30", py_ck)[1])
        rs_peak = normaliza_pico(req(RS_PORT, "/api/energy/profile?days=30", rs_ck)[1])
        checar("pico do perfil coincide", py_peak == rs_peak, f"{py_peak} vs {rs_peak}")

        # 6. summary: chaves e total idêntico (total inclui só dados semeados +
        #    o balde ao vivo; compara com tolerância de 1 Wh de integração)
        py_s, rs_s = req(PY_PORT, "/api/energy/summary", py_ck)[1], req(RS_PORT, "/api/energy/summary", rs_ck)[1]
        checar("summary: mesmas chaves", sorted(py_s) == sorted(rs_s))
        checar("summary: total ≥ semeado",
               abs(py_s["total"]["kwh"] - rs_s["total"]["kwh"]) < 0.01,
               f"py={py_s['total']} rs={rs_s['total']}")

        # 7. erros de validação com a mesma mensagem
        casos = [
            ("/api/energy/history?grouping=bimestral&days=7", "GET", None),
            ("/api/settings", "POST", {"energy_price_per_kwh": -1}),
            ("/api/settings", "POST", {"energy_currency": "<script>"}),
            ("/api/preferences", "POST", {"accent": "azul"}),
        ]
        for path, method, body in casos:
            py_e = req(PY_PORT, path, py_ck, method, body)
            rs_e = req(RS_PORT, path, rs_ck, method, body)
            checar(f"erro paridade {path} {method}", py_e[0] == rs_e[0] and py_e[1] == rs_e[1],
                   f"py={py_e} rs={rs_e}")

        # 8. 401 sem sessão
        py_401, rs_401 = req(PY_PORT, "/api/energy/summary"), req(RS_PORT, "/api/energy/summary")
        checar("401 sem sessão", py_401 == rs_401 and py_401[0] == 401, f"{py_401} vs {rs_401}")

        # 9. processes: mesmo formato de linha
        py_pr = req(PY_PORT, "/api/processes?sort=cpu&limit=5", py_ck)[1].get("rows", [])
        rs_pr = req(RS_PORT, "/api/processes?sort=cpu&limit=5", rs_ck)[1].get("rows", [])
        chaves_py = sorted(py_pr[0]) if py_pr else []
        chaves_rs = sorted(rs_pr[0]) if rs_pr else []
        checar("processes: mesmas chaves de linha", chaves_py == chaves_rs,
               f"py={chaves_py} rs={chaves_rs}")
        tipos_ok = all(
            isinstance(r.get(k), type(p.get(k)))
            for p, r in zip(py_pr, rs_pr)
            for k in chaves_py
        )
        checar("processes: mesmos tipos", tipos_ok)

        # 10. IPMI (mock igual nos dois): comparar sem history/ts (racy)
        py_i, rs_i = req(PY_PORT, "/api/ipmi", py_ck)[1], req(RS_PORT, "/api/ipmi", rs_ck)[1]
        for campo in ("available", "mock", "power_w", "bmc", "dcmi", "psu", "sensors",
                      "fans", "voltages", "temps", "powers", "others", "fan_avg_rpm", "temp_max_c"):
            checar(f"ipmi.{campo} idêntico", py_i[campo] == rs_i[campo],
                   f"py={json.dumps(py_i[campo])[:200]} rs={json.dumps(rs_i[campo])[:200]}")
        # controle de ventoinha: mesmo resultado nos dois
        py_f = req(PY_PORT, "/api/ipmi/fan", py_ck, "POST",
                   {"mode": "manual", "target_pct": 80, "profile": "dell"})[1]
        rs_f = req(RS_PORT, "/api/ipmi/fan", rs_ck, "POST",
                   {"mode": "manual", "target_pct": 80, "profile": "dell"})[1]
        checar("ipmi/fan idêntico", py_f == rs_f, f"py={py_f} rs={rs_f}")
        py_fan = req(PY_PORT, "/api/ipmi", py_ck)[1]["fan_control"]
        rs_fan = req(RS_PORT, "/api/ipmi", rs_ck)[1]["fan_control"]
        checar("ipmi fan_control persistido", py_fan == rs_fan, f"{py_fan} vs {rs_fan}")

        # 10b. Discos (fixture lsblk/mdstat igual nos dois): remove ts e compara
        py_d = req(PY_PORT, "/api/disks", py_ck)[1]
        rs_d = req(RS_PORT, "/api/disks", rs_ck)[1]
        py_d.pop("ts", None)
        rs_d.pop("ts", None)
        checar("api/disks idêntico", py_d == rs_d,
               f"\n  py={json.dumps(py_d, ensure_ascii=False)[:600]}\n  rs={json.dumps(rs_d, ensure_ascii=False)[:600]}")

        # 10c. Rede por processo: estrutura e rates (conexões ao vivo divergem)
        py_n = req(PY_PORT, "/api/network/processes?resolve=false", py_ck)[1]
        rs_n = req(RS_PORT, "/api/network/processes?resolve=false", rs_ck)[1]
        checar("netproc: rates idêntico", py_n["rates"] == rs_n["rates"],
               f"py={py_n['rates']} rs={rs_n['rates']}")
        checar("netproc: tool idêntico", py_n["tool"] == rs_n["tool"],
               f"py={py_n['tool']} rs={rs_n['tool']}")
        py_row = py_n["rows"][0] if py_n["rows"] else None
        rs_row = rs_n["rows"][0] if rs_n["rows"] else None
        if py_row and rs_row:
            checar("netproc: mesmas chaves de linha", sorted(py_row) == sorted(rs_row),
                   f"py={sorted(py_row)} rs={sorted(rs_row)}")
            if py_row.get("dests") and rs_row.get("dests"):
                checar("netproc: mesmas chaves de destino",
                       sorted(py_row["dests"][0]) == sorted(rs_row["dests"][0]))
        else:
            checar("netproc: linhas presentes nos dois", py_row is None and rs_row is None,
                   f"py={py_row is not None} rs={rs_row is not None}")

        # 10c-bis. Processos: sem threads como linhas, cmd/user reais e os
        # mesmos campos para os PIDs que existem nos dois backends.
        # Dois snapshots por backend: só comparamos PIDs cujos campos são
        # estáveis no PRÓPRIO backend (threads nascem/morrem o tempo todo).
        py_a = secao_processos(PY_PORT, py_ck)
        rs_a = secao_processos(RS_PORT, rs_ck)
        # Segunda leitura para separar churn real (processo que saiu ou trocou
        # de cmd entre as amostras) de divergência entre os backends. Sem isso,
        # um `postgres: startup recovering` que muda de título gera falso erro.
        py_b = secao_processos(PY_PORT, py_ck)
        rs_b = secao_processos(RS_PORT, rs_ck)
        for nome, dados, depois in (("py", py_a, py_b), ("rs", rs_a, rs_b)):
            # PID que sumiu do /proc e também não aparece na segunda leitura é
            # apenas um processo encerrado; thread listada como processo
            # continuaria presente e sem /proc/<pid>.
            persistentes = sorted(
                p for p in dados["nao_sao_processos"] if p in depois["linhas"]
            )
            checar(f"processos/{nome}: só PIDs de processo (sem threads)",
                   persistentes == [],
                   f"pids sem /proc persistentes: {persistentes[:10]}")
            checar(f"processos/{nome}: cmd preenchido", dados["sem_cmd"] == [],
                   f"sem cmd: {dados['sem_cmd'][:10]}")
            checar(f"processos/{nome}: usuário resolvido", dados["sem_usuario"] == [],
                   f"sem usuário: {dados['sem_usuario'][:10]}")
            checar(f"processos/{nome}: threads >= 1", dados["threads_invalidas"] == [],
                   f"threads inválidas: {dados['threads_invalidas'][:10]}")
            # A resposta e o /proc são lidos em instantes diferentes.
            # Exige >=90% exatos nas duas leituras e sinaliza erros acima de
            # 1 thread quando persistem no mesmo PID com o mesmo valor no /proc.
            repetidos = {(pid, real) for pid, _, real in depois["threads_fora_do_proc"]}
            divergentes = [linha for linha in dados["threads_fora_do_proc"]
                           if (linha[0], linha[2]) in repetidos]
            checar(f"processos/{nome}: threads = /proc (≥90% exatos)",
                   divergentes == []
                   and min(dados["threads_exatos_pct"], depois["threads_exatos_pct"]) >= 0.9,
                   f"divergências persistentes: {divergentes[:6]} "
                   f"exatos={dados['threads_exatos_pct']:.0%}/{depois['threads_exatos_pct']:.0%}")

        comuns = sorted(
            set(py_a["linhas"]) & set(rs_a["linhas"])
            & set(py_b["linhas"]) & set(rs_b["linhas"])
        )
        difs_campos = []
        for pid in comuns:
            a, b = py_a["linhas"][pid], rs_a["linhas"][pid]
            a2, b2 = py_b["linhas"][pid], rs_b["linhas"][pid]
            # Só compara campos estáveis no PRÓPRIO backend entre as duas
            # amostras; kernel threads e `postgres: startup ...` mudam o cmd.
            def estavel(x, y, campo):
                return x.get(campo) == y.get(campo)

            if not all(estavel(a, a2, c) and estavel(b, b2, c)
                       for c in ("name", "cmd", "user")):
                continue
            kernel = (a.get("cmd") or "").startswith("[") or (b.get("cmd") or "").startswith("[")
            if a.get("user") != b.get("user"):
                difs_campos.append((pid, "user", a.get("user"), b.get("user")))
            if not kernel:
                for campo in ("name", "cmd"):
                    if a.get(campo) != b.get(campo):
                        difs_campos.append((pid, campo, a.get(campo), b.get(campo)))
        checar("processos: campos iguais nos PIDs comuns", difs_campos == [],
               f"divergências: {difs_campos[:8]}")
        cobertura = len(comuns) / max(1, min(len(py_a["linhas"]), len(rs_a["linhas"])))
        checar("processos: cobertura de PIDs >= 80%", cobertura >= 0.8,
               f"py={len(py_a['linhas'])} rs={len(rs_a['linhas'])} comuns={len(comuns)}")

        # 10d. Arquivos: mesma sequência sobre o MESMO diretório (reset entre os dois)
        base = str(work / "paridade-files")
        def reset_base():
            shutil.rmtree(base, ignore_errors=True)
            os.makedirs(base, exist_ok=True)
        reset_base()
        py_files = secao_files(PY_PORT, py_ck, base)
        reset_base()
        rs_files = secao_files(RS_PORT, rs_ck, base)
        for campo in py_files:
            checar(f"files/{campo} idêntico", py_files[campo] == rs_files[campo],
                   f"\n  py={json.dumps(py_files[campo], ensure_ascii=False, default=str)[:300]}"
                   f"\n  rs={json.dumps(rs_files[campo], ensure_ascii=False, default=str)[:300]}")
        # places: estrutura igual (pools do mock)
        py_pl = req(PY_PORT, "/api/files/places", py_ck)[1]
        rs_pl = req(RS_PORT, "/api/files/places", rs_ck)[1]
        checar("files/places idêntico", py_pl == rs_pl,
               f"py={json.dumps(py_pl)[:300]} rs={json.dumps(rs_pl)[:300]}")

        # 10d-bis. /api/files/copy e /api/files/move pela ponte HTTP.
        base_extra = str(work / "paridade-files-extra")
        py_fx = secao_arquivos_extra(PY_PORT, py_ck, base_extra)
        rs_fx = secao_arquivos_extra(RS_PORT, rs_ck, base_extra)
        for campo in py_fx:
            checar(f"files_extra/{campo} idêntico", py_fx[campo] == rs_fx[campo],
                   f"\n  py={json.dumps(py_fx[campo], ensure_ascii=False, default=str)[:400]}"
                   f"\n  rs={json.dumps(rs_fx[campo], ensure_ascii=False, default=str)[:400]}")

        # 10e. Transferências: copy/move em segundo plano, erros e cancelamento
        py_xf = secao_transfers(PY_PORT, py_ck, work)
        rs_xf = secao_transfers(RS_PORT, rs_ck, work)
        for campo in py_xf:
            checar(f"transfers/{campo} idêntico", py_xf[campo] == rs_xf[campo],
                   f"\n  py={json.dumps(py_xf[campo], ensure_ascii=False, default=str)[:300]}"
                   f"\n  rs={json.dumps(rs_xf[campo], ensure_ascii=False, default=str)[:300]}")

        # 10e-bis. POST de settings válido + validação de query (422 do FastAPI).
        py_cfg = secao_config_extra(PY_PORT, py_ck)
        rs_cfg = secao_config_extra(RS_PORT, rs_ck)
        for campo in ("post", "get"):
            checar(f"config_extra/{campo} idêntico", py_cfg[campo] == rs_cfg[campo],
                   f"\n  py={json.dumps(py_cfg[campo], ensure_ascii=False)[:400]}"
                   f"\n  rs={json.dumps(rs_cfg[campo], ensure_ascii=False)[:400]}")
        for campo in py_cfg["erros"]:
            checar(f"config_extra/erro {campo} idêntico",
                   py_cfg["erros"][campo] == rs_cfg["erros"][campo],
                   f"\n  py={json.dumps(py_cfg['erros'][campo], ensure_ascii=False)[:400]}"
                   f"\n  rs={json.dumps(rs_cfg['erros'][campo], ensure_ascii=False)[:400]}")
        # `resolve` NÃO é parâmetro do Python (sai das configurações): query
        # extra é ignorada → 200. Corpos ao vivo divergem por natureza; compara
        # status e estrutura.
        py_rl = req(PY_PORT, "/api/network/processes?resolve=xpto", py_ck)
        rs_rl = req(RS_PORT, "/api/network/processes?resolve=xpto", rs_ck)
        py_lin = py_rl[1].get("rows", [{}])[0] if py_rl[1].get("rows") else {}
        rs_lin = rs_rl[1].get("rows", [{}])[0] if rs_rl[1].get("rows") else {}
        checar("config_extra: query extra (resolve=xpto) ignorada nos dois",
               py_rl[0] == rs_rl[0] == 200
               and sorted(py_rl[1]) == sorted(rs_rl[1])
               and sorted(py_lin) == sorted(rs_lin)
               and sorted((py_lin.get("dests") or [{}])[0]) == sorted((rs_lin.get("dests") or [{}])[0]),
               f"py={py_rl[0]}/{sorted(py_rl[1])}/{sorted(py_lin)} "
               f"rs={rs_rl[0]}/{sorted(rs_rl[1])}/{sorted(rs_lin)}")

        # 10e-ter. Validação de corpos no formato do FastAPI/Pydantic.
        py_corpos = secao_corpos(PY_PORT, py_ck)
        rs_corpos = secao_corpos(RS_PORT, rs_ck)
        for campo in py_corpos:
            checar(f"corpos/{campo} idêntico", py_corpos[campo] == rs_corpos[campo],
                   f"\n  py={json.dumps(py_corpos[campo], ensure_ascii=False)[:400]}"
                   f"\n  rs={json.dumps(rs_corpos[campo], ensure_ascii=False)[:400]}")

        # 10f. Montagens FTP: mini servidor FTP de teste + mesma sequência nos dois
        ftp_porta = _porta_livre()
        ftp_raiz = work / "paridade-ftp-raiz"
        ftp_raiz.mkdir()
        with (work / "paridade-ftp-servidor.log").open("wb") as ftp_log:
            ftp_proc = subprocess.Popen(
                [sys.executable, str(RAIZ / "rust" / "tests" / "ftp_servidor_teste.py"),
                 str(ftp_porta), str(ftp_raiz)],
                stdout=subprocess.DEVNULL, stderr=ftp_log,
            )
        try:
            ftp_ok = _espera_ftp(ftp_porta)
            py_ftp = secao_ftp(PY_PORT, py_ck, ftp_porta, work)
            shutil.rmtree(ftp_raiz)
            ftp_raiz.mkdir()
            rs_ftp = secao_ftp(RS_PORT, rs_ck, ftp_porta, work)
        finally:
            parar(ftp_proc)
        for campo in py_ftp:
            checar(f"ftp/{campo} idêntico", py_ftp[campo] == rs_ftp[campo],
                   f"\n  py={json.dumps(py_ftp[campo], ensure_ascii=False, default=str)[:300]}"
                   f"\n  rs={json.dumps(rs_ftp[campo], ensure_ascii=False, default=str)[:300]}")
        # checagens absolutas: comparações py==rs não detectam "os dois quebrados"
        checar("ftp: mounts criados nos dois backends",
               py_ftp["mount_create"][0] == 200 and rs_ftp["mount_create"][0] == 200,
               f"py={py_ftp['mount_create'][0]} rs={rs_ftp['mount_create'][0]}"
               + ("" if ftp_ok else " — servidor FTP de teste não subiu"))
        checar("ftp: transferências done nos dois backends",
               (py_ftp.get("xfer_ftp_para_local_job") or {}).get("status") == "done"
               and (rs_ftp.get("xfer_ftp_para_local_job") or {}).get("status") == "done",
               f"py={(py_ftp.get('xfer_ftp_para_local_job') or {}).get('status')} "
               f"rs={(rs_ftp.get('xfer_ftp_para_local_job') or {}).get('status')}")

        # 10g. Terminal PTY: contrato do WebSocket (usuário inexistente e sem sessão)
        py_term = secao_terminal(PY_PORT, py_ck)
        rs_term = secao_terminal(RS_PORT, rs_ck)
        for campo in ("handshake_usuario", "erro_usuario", "sem_sessao"):
            checar(f"terminal/{campo} idêntico", py_term[campo] == rs_term[campo],
                   f"py={py_term[campo]!r} rs={rs_term[campo]!r}")
        if not py_term["dev_existe"]:
            checar("terminal: usuário inexistente devolve err nos dois",
                   (py_term.get("erro_usuario") or {}).get("t") == "err"
                   and (rs_term.get("erro_usuario") or {}).get("t") == "err",
                   f"py={py_term.get('erro_usuario')} rs={rs_term.get('erro_usuario')}")
        checar("terminal: sem sessão rejeitado com 403 nos dois",
               py_term["sem_sessao"] == rs_term["sem_sessao"] == 403,
               f"py={py_term['sem_sessao']} rs={rs_term['sem_sessao']}")

        # 10g-bis. WebSocket de métricas: hello/sample e rejeição sem sessão.
        py_wsm = secao_ws_metrics(PY_PORT, py_ck)
        rs_wsm = secao_ws_metrics(RS_PORT, rs_ck)
        for campo in ("handshake", "hello_tipo", "hello_chaves", "hello_sistema",
                      "hello_sistema_forma", "history_len_positiva", "history_forma",
                      "sample", "sem_sessao"):
            checar(f"ws/metrics/{campo} idêntico", py_wsm.get(campo) == rs_wsm.get(campo),
                   f"py={json.dumps(py_wsm.get(campo), ensure_ascii=False)[:400]} "
                   f"rs={json.dumps(rs_wsm.get(campo), ensure_ascii=False)[:400]}"
                   f" (exceções: py={py_wsm.get('excecao')} rs={rs_wsm.get('excecao')})")
        checar("ws/metrics: handshake 101 e sem sessão 403",
               py_wsm["handshake"] == rs_wsm["handshake"] == 101
               and py_wsm["sem_sessao"] == rs_wsm["sem_sessao"] == 403,
               f"py={py_wsm['handshake']}/{py_wsm['sem_sessao']} "
               f"rs={rs_wsm['handshake']}/{rs_wsm['sem_sessao']}")

        # 10h. Mídias LTO/CD-DVD (beta): gate, inventário fixture e validações
        media_base = str(work / "paridade-media")
        shutil.rmtree(media_base, ignore_errors=True)
        os.makedirs(media_base)
        py_media = secao_media(PY_PORT, py_ck, media_base)
        shutil.rmtree(media_base, ignore_errors=True)
        os.makedirs(media_base)
        rs_media = secao_media(RS_PORT, rs_ck, media_base)
        for campo in py_media:
            checar(f"media/{campo} idêntico", py_media[campo] == rs_media[campo],
                   f"\n  py={json.dumps(py_media[campo], ensure_ascii=False, default=str)[:400]}"
                   f"\n  rs={json.dumps(rs_media[campo], ensure_ascii=False, default=str)[:400]}")
        checar("media: gate desligado devolve 403 nos dois",
               py_media["gate_devices"][0] == rs_media["gate_devices"][0] == 403
               and py_media["gate_jobs"][0] == rs_media["gate_jobs"][0] == 403,
               f"py={py_media['gate_devices'][0]}/{py_media['gate_jobs'][0]} "
               f"rs={rs_media['gate_devices'][0]}/{rs_media['gate_jobs'][0]}")
        checar("media: inventário mock idêntico e marcado",
               py_media["devices"][0] == rs_media["devices"][0] == 200
               and py_media["devices"][1].get("mock") is True
               and rs_media["devices"][1].get("mock") is True,
               f"py={py_media['devices'][0]} rs={rs_media['devices'][0]}")

        # 11. rate-limit POR ÚLTIMO: 5 erros → 429 trava 127.0.0.1 nos dois
        import re as _re
        for _ in range(5):
            req(PY_PORT, "/api/login", method="POST", body={"username": "dev", "password": "errada"})
            req(RS_PORT, "/api/login", method="POST", body={"username": "dev", "password": "errada"})
        py_429 = req(PY_PORT, "/api/login", method="POST", body={"username": "dev", "password": "dev"})
        rs_429 = req(RS_PORT, "/api/login", method="POST", body={"username": "dev", "password": "dev"})
        padrao = _re.compile(r"^Muitas tentativas\. Tente de novo em \d+ s\.$")
        checar(
            "rate-limit 429 paridade",
            py_429[0] == rs_429[0] == 429
            and padrao.match(py_429[1].get("detail", ""))
            and padrao.match(rs_429[1].get("detail", "")),
            f"py={py_429} rs={rs_429}",
        )

        # 12. logout encerra a sessão nos dois
        req(PY_PORT, "/api/logout", py_ck, "POST")
        req(RS_PORT, "/api/logout", rs_ck, "POST")
        py_out, rs_out = req(PY_PORT, "/api/me", py_ck), req(RS_PORT, "/api/me", rs_ck)
        checar("logout revoga sessão", py_out[0] == rs_out[0] == 401)

        # 13. TLS nativo (Fase 3e): mesmas variáveis e mesmo contrato HTTPS/WSS
        if not shutil.which("openssl"):
            print("⏭  TLS: openssl ausente — seção ignorada")
        else:
            tls_dir = (work / "paridade-tls")
            tls_dir.mkdir(parents=True, exist_ok=True)
            cert, key = tls_dir / "cert.pem", tls_dir / "key.pem"
            if not (cert.is_file() and key.is_file()):
                subprocess.run(
                    ["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes",
                     "-days", "1", "-subj", "/CN=127.0.0.1",
                     "-addext", "subjectAltName=IP:127.0.0.1",
                     "-keyout", str(key), "-out", str(cert)],
                    check=True, capture_output=True,
                )
            py_tls_dir = (work / "paridade-py-tls")
            rs_tls_dir = (work / "paridade-rust-tls")
            for d in (py_tls_dir, rs_tls_dir):
                shutil.rmtree(d, ignore_errors=True)
                d.mkdir(parents=True)
                seed_energy(d)
                (d / "settings.json").write_text(json.dumps({
                    "power_idle_w": 15.0, "power_max_w": 65.0, "resolve_dns": True,
                    "beta_media_drives": False, "energy_price_per_kwh": 0.85,
                    "energy_currency": "R$",
                }))
                (d / "users.json").write_text(json.dumps({"dev": {"accent": "#36d6c0"}}))

            py_tls_port, rs_tls_port = _porta_livre(), _porta_livre()
            while rs_tls_port == py_tls_port:
                rs_tls_port = _porta_livre()
            env_tls = {**env_comum, "PANEL_TLS_CERT": str(cert), "PANEL_TLS_KEY": str(key)}
            py_t = subprocess.Popen(
                [py_bin, str(RAIZ / "run.py")],
                env={**env_tls, "PANEL_PORT": str(py_tls_port), "PANEL_DATA_DIR": str(py_tls_dir)},
                cwd=work, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            )
            rs_t = subprocess.Popen(
                [rs_bin],
                env={**env_tls, "PANEL_PORT": str(rs_tls_port), "PANEL_DATA_DIR": str(rs_tls_dir)},
                cwd=work, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            )
            try:
                assert _espera_https(py_tls_port), "backend Python TLS não subiu"
                assert _espera_https(rs_tls_port), "backend Rust TLS não subiu"
                py_tls = secao_tls(py_tls_port)
                rs_tls = secao_tls(rs_tls_port)
                for campo in py_tls:
                    checar(f"tls/{campo} idêntico", py_tls[campo] == rs_tls[campo],
                           f"py={py_tls[campo]!r} rs={rs_tls[campo]!r}")
                checar("tls: cookie marcado Secure nos dois",
                       py_tls["cookie_secure"] is True and rs_tls["cookie_secure"] is True,
                       f"py={py_tls['cookie_secure']} rs={rs_tls['cookie_secure']}")
                checar("tls: HTTPS serve o frontend nos dois",
                       py_tls["index"][0] == rs_tls["index"][0] == 200,
                       f"py={py_tls['index']} rs={rs_tls['index']}")
            finally:
                for proc in (py_t, rs_t):
                    parar(proc)

        print()
        if FALHAS:
            print(f"❌ {len(FALHAS)} divergência(ões): {FALHAS}")
            return 1
        print(f"✅ Paridade total em {CHECAGENS} checagens.")
        return 0
    except Exception:
        for path in logs:
            print(f"--- {path.name} ---\n{path.read_text(errors='replace')[-4000:]}", file=sys.stderr)
        raise
    finally:
        parar(py)
        parar(rs)


if __name__ == "__main__":
    sys.exit(main())
