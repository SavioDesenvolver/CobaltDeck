"""Terminal WebSocket: abre um PTY para o usuário autenticado.

Usa os módulos `pty` e `termios` do Python padrão (Linux/Debian).
Cada sessão executa o shell do usuário com UID/GID corretos.
"""
from __future__ import annotations

import asyncio
import codecs
import json
import os
import pty
import signal
import struct
import termios
import time
from pathlib import Path


def _pick_shell(pw_shell: str | None) -> str:
    for candidate in (pw_shell, "/bin/bash", "/bin/sh"):
        if candidate and Path(candidate).is_file() and os.access(candidate, os.X_OK):
            return candidate
    return "/bin/sh"


def _resize_pty(fd: int, cols: int, rows: int) -> None:
    cols = max(10, min(500, cols))
    rows = max(4, min(200, rows))
    packed = struct.pack("HHHH", rows, cols, 0, 0)
    try:
        import fcntl
        fcntl.ioctl(fd, termios.TIOCSWINSZ, packed)
    except OSError:
        pass


async def pty_session(websocket, user: str) -> None:
    """Gerencia uma sessão de terminal PTY sobre um WebSocket.

    Protocolo (JSON):
      cliente -> servidor:
        {"t": "d", "data": "<texto>"}
        {"t": "resize", "cols": N, "rows": M}
        {"t": "ping"}
      servidor -> cliente:
        {"t": "d", "data": "<texto>"}
        {"t": "exit", "code": N}
        {"t": "err", "msg": "..."}
    """
    import fcntl
    import pwd

    try:
        pw = pwd.getpwnam(user)
    except KeyError:
        await websocket.send_json({"t": "err", "msg": f"Usuário {user!r} não encontrado."})
        return

    shell = _pick_shell(pw.pw_shell)
    home = pw.pw_dir if Path(pw.pw_dir).is_dir() else "/"

    env = {
        name: value for name, value in os.environ.items()
        if name in {"LANG", "LANGUAGE", "TZ"} or name.startswith("LC_")
    }
    env.update({
        "HOME": home,
        "USER": user,
        "LOGNAME": user,
        "SHELL": shell,
        "TERM": "xterm-256color",
        "COLORTERM": "truecolor",
        "LANG": env.get("LANG", "pt_BR.UTF-8"),
        "PATH": "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
    })

    master_fd, slave_fd = pty.openpty()
    pid = os.fork()
    if pid == 0:
        try:
            os.setsid()
            fcntl.ioctl(slave_fd, termios.TIOCSCTTY, 0)
            os.dup2(slave_fd, 0)
            os.dup2(slave_fd, 1)
            os.dup2(slave_fd, 2)
            os.close(master_fd)
            os.close(slave_fd)
            os.initgroups(user, pw.pw_gid)
            os.setgid(pw.pw_gid)
            os.setuid(pw.pw_uid)
            os.chdir(home)
            os.execve(shell, ["-" + os.path.basename(shell)], env)
        except Exception:
            pass
        os._exit(1)

    os.close(slave_fd)
    os.set_blocking(master_fd, False)
    loop = asyncio.get_running_loop()

    def reap_child() -> int:
        try:
            exited, status = os.waitpid(pid, os.WNOHANG)
            if not exited:
                try:
                    os.killpg(pid, signal.SIGHUP)
                except ProcessLookupError:
                    # O filho pode ainda não ter criado o grupo de processo.
                    try:
                        os.kill(pid, signal.SIGHUP)
                    except ProcessLookupError:
                        pass
                for _ in range(20):
                    exited, status = os.waitpid(pid, os.WNOHANG)
                    if exited:
                        break
                    time.sleep(0.01)
                else:
                    try:
                        os.kill(pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                    _, status = os.waitpid(pid, 0)
            return os.waitstatus_to_exitcode(status)
        except ChildProcessError:
            return 0

    async def read_pty() -> None:
        decoder = codecs.getincrementaldecoder("utf-8")(errors="replace")
        while True:
            readable = asyncio.Event()
            loop.add_reader(master_fd, readable.set)
            try:
                await readable.wait()
            finally:
                loop.remove_reader(master_fd)
            try:
                data = os.read(master_fd, 8192)
            except BlockingIOError:
                continue
            except OSError:
                data = b""
            text = decoder.decode(data, final=not data)
            if text:
                await websocket.send_json({"t": "d", "data": text})
            if not data:
                return

    async def write_pty() -> None:
        while True:
            raw = await websocket.receive_text()
            try:
                msg = json.loads(raw)
            except ValueError:
                continue
            if not isinstance(msg, dict):
                continue
            kind = msg.get("t")
            if kind == "d" and isinstance(msg.get("data"), str):
                remaining = memoryview(msg["data"].encode())
                while remaining:
                    try:
                        remaining = remaining[os.write(master_fd, remaining):]
                    except BlockingIOError:
                        await asyncio.sleep(0.01)
            elif kind == "resize":
                cols, rows = msg.get("cols", 80), msg.get("rows", 24)
                if type(cols) is int and type(rows) is int:
                    _resize_pty(master_fd, cols, rows)

    reader = asyncio.create_task(read_pty())
    writer = asyncio.create_task(write_pty())
    clean_exit = False
    try:
        done, _ = await asyncio.wait((reader, writer), return_when=asyncio.FIRST_COMPLETED)
        clean_exit = reader in done and reader.exception() is None
    finally:
        reader.cancel()
        writer.cancel()
        await asyncio.gather(reader, writer, return_exceptions=True)
        os.close(master_fd)
        code = await asyncio.to_thread(reap_child)
    if clean_exit:
        await websocket.send_json({"t": "exit", "code": code})
