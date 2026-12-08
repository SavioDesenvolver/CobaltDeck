#!/usr/bin/env python3
"""Mini servidor FTP de teste (100% biblioteca padrão) para a paridade CobaltDeck.

Uso: python3 ftp_servidor_teste.py <porta> <raiz>

Sobe um servidor FTP em <porta> que persiste tudo em <raiz>: cada caminho FTP
"/a/b" mapeia para <raiz>/a/b. Aceita qualquer credencial (USER/PASS quaisquer)
— é um servidor de teste para exercitar os clientes ftplib (Python) e suppaftp
(Rust) na seção de montagens FTP do harness rust/tests/paridade.py, que sobe
este processo separado e o mata no fim.

Comandos: USER PASS TYPE SYST FEAT OPTS PWD CWD CDUP MKD RMD DELE RNFR RNTO
SIZE MDTM NOOP QUIT PASV LIST MLSD STOR RETR

- MLSD: fatos type/size/modify (modify em UTC, formato YYYYMMDDHHMMSS).
- LIST: formato Unix clássico de `ls -l` — o parser fallback dos backends usa
  regex sobre ele (`-rw-r--r-- 1 owner group size Mon DD HH:MM nome`).
- PASV: um socket de dados efêmero por transferência, no mesmo host do controle.
- Erros: 550 (inexistente/inválido em CWD/MKD duplicado/DELE/RMD/SIZE/RETR/STOR),
  257 (MKD ok), 250 (CWD/DELE/RMD/RNTO ok), 213 (SIZE/MDTM), 350 (RNFR),
  150/226 para transferências.
- Logs em stderr; roda em primeiro plano até receber SIGTERM.
"""
from __future__ import annotations

import socket
import sys
import threading
import time
from datetime import datetime, timezone
from pathlib import Path

MESES = ("Jan", "Feb", "Mar", "Apr", "May", "Jun",
         "Jul", "Aug", "Sep", "Oct", "Nov", "Dec")


def log(msg: str) -> None:
    print(f"[ftp-servidor] {msg}", file=sys.stderr, flush=True)


def _norm(remoto: str, cwd: str) -> str:
    """Normaliza um caminho FTP (absoluto ou relativo ao cwd) sem escapar da raiz."""
    p = (remoto or "").replace("\\", "/")
    if not p.startswith("/"):
        p = (cwd.rstrip("/") or "") + "/" + p
    partes: list[str] = []
    for seg in p.split("/"):
        if seg in ("", "."):
            continue
        if seg == "..":
            if partes:
                partes.pop()
            continue
        partes.append(seg)
    return "/" + "/".join(partes)


class Sessao(threading.Thread):
    """Uma conexão de controle FTP (thread própria, sessão com cwd/TYPE próprios)."""

    def __init__(self, conn: socket.socket, addr, raiz: Path, host: str) -> None:
        super().__init__(daemon=True)
        self.conn = conn
        self.addr = addr
        self.raiz = raiz
        self.host = host
        self.cwd = "/"
        self.binario = False  # TYPE I (binário) / A (ascii)
        self.rnfr: str | None = None
        self.pasv: socket.socket | None = None
        self.usuario: str | None = None
        self.autenticado = False
        self.ativo = True

    # ------------------------- infraestrutura -------------------------
    def responder(self, linha: str) -> None:
        log(f"> {linha}")
        self.conn.sendall((linha + "\r\n").encode("utf-8"))

    def real(self, remoto: str) -> Path:
        """Mapeia um caminho FTP para o FS real sob a raiz."""
        rel = _norm(remoto, self.cwd).lstrip("/")
        return self.raiz / rel if rel else self.raiz

    def _logado(self) -> bool:
        if self.autenticado:
            return True
        self.responder("530 Faça login primeiro (USER/PASS).")
        return False

    def fechar_pasv(self) -> None:
        if self.pasv is not None:
            try:
                self.pasv.close()
            except OSError:
                pass
            self.pasv = None

    def run(self) -> None:
        log(f"conexão de controle de {self.addr[0]}:{self.addr[1]}")
        buf = b""
        try:
            self.responder("220 CobaltDeck FTP de teste pronto.")
            while self.ativo:
                dados = self.conn.recv(4096)
                if not dados:
                    break
                buf += dados
                while b"\r\n" in buf:
                    bruto, buf = buf.split(b"\r\n", 1)
                    linha = bruto.decode("utf-8", "replace").strip()
                    if linha:
                        try:
                            self.comando(linha)
                        except OSError as exc:
                            log(f"erro de socket em '{linha}': {exc}")
                            return
                    if not self.ativo:
                        break
        except OSError:
            pass
        finally:
            self.fechar_pasv()
            try:
                self.conn.close()
            except OSError:
                pass
            log(f"conexão encerrada {self.addr[0]}:{self.addr[1]}")

    def comando(self, linha: str) -> None:
        verbo, _, arg = linha.partition(" ")
        verbo = verbo.upper()
        metodos = {
            "USER": self.cmd_user, "PASS": self.cmd_pass, "TYPE": self.cmd_type,
            "SYST": self.cmd_syst, "FEAT": self.cmd_feat, "OPTS": self.cmd_opts,
            "PWD": self.cmd_pwd, "XPWD": self.cmd_pwd,
            "CWD": self.cmd_cwd, "CDUP": self.cmd_cdup,
            "MKD": self.cmd_mkd, "XMKD": self.cmd_mkd,
            "RMD": self.cmd_rmd, "XRMD": self.cmd_rmd,
            "DELE": self.cmd_dele, "RNFR": self.cmd_rnfr, "RNTO": self.cmd_rnto,
            "SIZE": self.cmd_size, "MDTM": self.cmd_mdtm,
            "NOOP": self.cmd_noop, "QUIT": self.cmd_quit,
            "PASV": self.cmd_pasv, "LIST": self.cmd_list, "MLSD": self.cmd_mlsd,
            "STOR": self.cmd_stor, "RETR": self.cmd_retr,
        }
        fn = metodos.get(verbo)
        if fn is None:
            self.responder(f"502 Comando não implementado: {verbo}.")
            return
        fn(arg.strip())

    # ------------------------- autenticação/sessão -------------------------
    def cmd_user(self, arg: str) -> None:
        self.usuario = arg or "anonymous"
        self.autenticado = False
        self.responder("331 Usuário aceito, envie a senha.")

    def cmd_pass(self, arg: str) -> None:
        if self.usuario is None:
            self.responder("503 Envie USER primeiro.")
            return
        self.autenticado = True
        log(f"login de '{self.usuario}' aceito (credenciais quaisquer)")
        self.responder(f"230 Login ok. Bem-vindo, {self.usuario}.")

    def cmd_type(self, arg: str) -> None:
        tipo = arg.split(" ")[0].upper() if arg else "A"
        self.binario = tipo == "I"
        self.responder("200 Tipo definido.")

    def cmd_syst(self, arg: str) -> None:
        self.responder("215 UNIX Type: L8")

    def cmd_feat(self, arg: str) -> None:
        feats = ("MLSD", "MLST type;size;modify;", "SIZE", "MDTM", "UTF8")
        corpo = "".join(f" {f}\r\n" for f in feats)
        self.conn.sendall(b"211-Features:\r\n" + corpo.encode("utf-8") + b"211 End\r\n")

    def cmd_opts(self, arg: str) -> None:
        if arg.upper().startswith("MLST"):
            self.responder("200 MLST OPTS type;size;modify;")
        else:
            self.responder("200 OPTS aceito.")

    def cmd_noop(self, arg: str) -> None:
        self.responder("200 NOOP ok.")

    def cmd_quit(self, arg: str) -> None:
        self.responder("221 Tchau.")
        self.ativo = False

    # ------------------------- sistema de arquivos -------------------------
    def cmd_pwd(self, arg: str) -> None:
        if not self._logado():
            return
        self.responder(f'257 "{self.cwd}" é o diretório atual.')

    def cmd_cwd(self, arg: str) -> None:
        if not self._logado():
            return
        alvo = self.real(arg or "/")
        if not alvo.is_dir():
            self.responder("550 Diretório não encontrado.")
            return
        self.cwd = _norm(arg or "/", self.cwd)
        self.responder(f'250 CWD ok. Diretório atual: "{self.cwd}".')

    def cmd_cdup(self, arg: str) -> None:
        self.cmd_cwd("..")

    def cmd_mkd(self, arg: str) -> None:
        if not self._logado():
            return
        if not arg:
            self.responder("501 Caminho ausente.")
            return
        alvo = self.real(arg)
        try:
            alvo.mkdir()  # só um nível: servidor real exige o pai existente
        except FileExistsError:
            self.responder("550 Já existe um item com esse nome.")
            return
        except OSError as exc:
            self.responder(f"550 {exc}.")
            return
        self.responder(f'257 "{_norm(arg, self.cwd)}" criado.')

    def cmd_rmd(self, arg: str) -> None:
        if not self._logado():
            return
        alvo = self.real(arg) if arg else None
        if alvo is None or alvo == self.raiz or not alvo.is_dir():
            self.responder("550 Diretório não encontrado.")
            return
        try:
            alvo.rmdir()
        except OSError as exc:
            self.responder(f"550 {exc}.")
            return
        self.responder("250 RMD ok.")

    def cmd_dele(self, arg: str) -> None:
        if not self._logado():
            return
        alvo = self.real(arg) if arg else None
        if alvo is None or alvo == self.raiz or not alvo.is_file():
            self.responder("550 Arquivo não encontrado.")
            return
        try:
            alvo.unlink()
        except OSError as exc:
            self.responder(f"550 {exc}.")
            return
        self.responder("250 DELE ok.")

    def cmd_rnfr(self, arg: str) -> None:
        if not self._logado():
            return
        alvo = self.real(arg) if arg else None
        if alvo is None or alvo == self.raiz or not alvo.exists():
            self.responder("550 Origem não encontrada.")
            return
        self.rnfr = _norm(arg, self.cwd)
        self.responder("350 Pronto para RNTO.")

    def cmd_rnto(self, arg: str) -> None:
        if not self._logado():
            return
        if self.rnfr is None:
            self.responder("503 Envie RNFR primeiro.")
            return
        if not arg:
            self.responder("501 Destino ausente.")
            return
        origem, destino = self.real(self.rnfr), self.real(arg)
        self.rnfr = None
        if destino.exists():
            self.responder("550 Destino já existe.")
            return
        try:
            origem.rename(destino)
        except OSError as exc:
            self.responder(f"550 {exc}.")
            return
        self.responder("250 RNTO ok.")

    def cmd_size(self, arg: str) -> None:
        if not self._logado():
            return
        alvo = self.real(arg) if arg else None
        if alvo is None or not alvo.is_file():
            self.responder("550 Arquivo não encontrado.")
            return
        self.responder(f"213 {alvo.stat().st_size}")

    def cmd_mdtm(self, arg: str) -> None:
        if not self._logado():
            return
        alvo = self.real(arg) if arg else None
        if alvo is None or not alvo.exists():
            self.responder("550 Não encontrado.")
            return
        dt = datetime.fromtimestamp(alvo.stat().st_mtime, tz=timezone.utc)
        self.responder("213 " + dt.strftime("%Y%m%d%H%M%S"))

    # ------------------------- transferências -------------------------
    def cmd_pasv(self, arg: str) -> None:
        if not self._logado():
            return
        self.fechar_pasv()
        srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        try:
            srv.bind((self.host, 0))
            srv.listen(4)
        except OSError as exc:
            self.responder(f"425 Sem porta de dados disponível: {exc}.")
            return
        srv.settimeout(20)
        self.pasv = srv
        porta_dados = srv.getsockname()[1]
        octetos = self.host.split(".")
        self.responder(
            f"227 Entrando em modo passivo ({','.join(octetos)},"
            f"{porta_dados // 256},{porta_dados % 256}).")

    def _aceitar(self):
        """Aceita a conexão de dados aberta pelo cliente após o PASV."""
        srv = self.pasv
        conn = None
        if srv is not None:
            try:
                conn, _ = srv.accept()
                conn.settimeout(60)
            except OSError:
                conn = None
        if conn is None:
            self.fechar_pasv()
            self.responder("425 Não foi possível abrir a conexão de dados.")
        return conn

    def _listar_linhas(self, remoto: str) -> list[str] | None:
        alvo = self.real(remoto or self.cwd)
        if not alvo.is_dir():
            return None
        linhas: list[str] = []
        for p in sorted(alvo.iterdir(), key=lambda x: x.name):
            st = p.stat()
            if p.is_dir():
                tipo, perms, sz = "d", "rwxr-xr-x", 4096
            else:
                tipo, perms, sz = "-", "rw-r--r--", st.st_size
            lt = time.localtime(st.st_mtime)
            data = f"{MESES[lt.tm_mon - 1]} {lt.tm_mday:2d} {lt.tm_hour:02d}:{lt.tm_min:02d}"
            linhas.append(f"{tipo}{perms}   1 owner group {sz:>12} {data} {p.name}")
        return linhas

    def _mlsd_linhas(self, remoto: str) -> list[str] | None:
        alvo = self.real(remoto or self.cwd)
        if not alvo.is_dir():
            return None
        linhas: list[str] = []
        for p in sorted(alvo.iterdir(), key=lambda x: x.name):
            st = p.stat()
            modify = datetime.fromtimestamp(st.st_mtime, tz=timezone.utc).strftime("%Y%m%d%H%M%S")
            if p.is_dir():
                fatos = f"type=dir;modify={modify};"
            else:
                fatos = f"type=file;size={st.st_size};modify={modify};"
            linhas.append(f"{fatos} {p.name}")
        return linhas

    def _enviar_linhas(self, linhas: list[str]) -> None:
        conn = self._aceitar()
        if conn is None:
            return
        try:
            with conn:
                for linha in linhas:
                    conn.sendall((linha + "\r\n").encode("utf-8"))
        except OSError as exc:
            self.responder(f"426 Transferência interrompida: {exc}.")
            return
        finally:
            self.fechar_pasv()
        self.responder("226 Listagem concluída.")

    def cmd_list(self, arg: str) -> None:
        if not self._logado():
            return
        remoto = self.cwd
        if arg:
            cand = [p for p in arg.split() if not p.startswith("-")]
            if cand:
                remoto = cand[-1]
        linhas = self._listar_linhas(remoto)
        if linhas is None:
            self.fechar_pasv()
            self.responder("550 Diretório não encontrado.")
            return
        self.responder("150 Abrindo conexão de dados para LIST.")
        self._enviar_linhas(linhas)

    def cmd_mlsd(self, arg: str) -> None:
        if not self._logado():
            return
        linhas = self._mlsd_linhas(arg)
        if linhas is None:
            self.fechar_pasv()
            self.responder("550 Diretório não encontrado.")
            return
        self.responder("150 Abrindo conexão de dados para MLSD.")
        self._enviar_linhas(linhas)

    def cmd_retr(self, arg: str) -> None:
        if not self._logado():
            return
        alvo = self.real(arg) if arg else None
        if alvo is None or not alvo.is_file():
            self.fechar_pasv()
            self.responder("550 Arquivo não encontrado.")
            return
        self.responder("150 Abrindo conexão de dados para RETR.")
        conn = self._aceitar()
        if conn is None:
            return
        try:
            with alvo.open("rb") as fh, conn:
                while True:
                    bloco = fh.read(65536)
                    if not bloco:
                        break
                    conn.sendall(bloco)
        except OSError as exc:
            self.responder(f"426 Transferência interrompida: {exc}.")
            return
        finally:
            self.fechar_pasv()
        self.responder("226 Transferência concluída.")

    def cmd_stor(self, arg: str) -> None:
        if not self._logado():
            return
        alvo = self.real(arg) if arg else None
        if alvo is None or alvo == self.raiz or alvo.is_dir():
            self.fechar_pasv()
            self.responder("550 Caminho inválido para STOR.")
            return
        if not alvo.parent.is_dir():
            self.fechar_pasv()
            self.responder("550 Diretório pai não encontrado.")
            return
        self.responder("150 Pronto para receber dados.")
        conn = self._aceitar()
        if conn is None:
            return
        try:
            with alvo.open("wb") as fh, conn:
                while True:
                    bloco = conn.recv(65536)
                    if not bloco:
                        break
                    fh.write(bloco)
        except OSError as exc:
            self.responder(f"426 Transferência interrompida: {exc}.")
            return
        finally:
            self.fechar_pasv()
        self.responder("226 Transferência concluída.")


def servir(porta: int, raiz: Path, host: str = "127.0.0.1") -> None:
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind((host, porta))
    srv.listen(16)
    log(f"servindo {raiz} em {host}:{porta}")
    while True:
        try:
            conn, addr = srv.accept()
        except OSError:
            break
        conn.settimeout(300)
        Sessao(conn, addr, raiz, host).start()


if __name__ == "__main__":
    if len(sys.argv) != 3:
        print("uso: ftp_servidor_teste.py <porta> <raiz>", file=sys.stderr)
        sys.exit(2)
    _porta, _raiz = int(sys.argv[1]), Path(sys.argv[2])
    _raiz.mkdir(parents=True, exist_ok=True)
    servir(_porta, _raiz)
