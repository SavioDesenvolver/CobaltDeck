"""Terminal WebSocket: abre um PTY para o usuário autenticado.

Usa os módulos `pty` e `termios` do Python padrão (Linux/Debian).
Cada sessão executa o shell do usuário com UID/GID corretos.
"""
from __future__ import annotations

import asyncio
import json
import os
import pty
import select
import shutil
import signal
import struct
import termios
from pathlib import Path


def _pick_shell(pw_shell: str | None) -> str:
    for candidate in (pw_shell, "/bin/bash", "/bin/sh"):
        if candidate and Path(candidate).is_file() and os.access(candidate, os.X_OK):
            return candidate
    return "/bin/sh"


def _read_pty_chunk(fd: int) -> bytes | None:
    try:
        r, _, _ = select.select([fd], [], [], 0.25)
    except (OSError, ValueError):
        return None
    if not r:
        return b""
    try:
        data = os.read(fd, 8192)
        return data if data else None
    except OSError:
        return None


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

    env = os.environ.copy()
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
    loop = asyncio.get_running_loop()
    closed = asyncio.Event()

    def _cleanup_child() -> int:
        try:
            os.killpg(pid, signal.SIGHUP)
        except ProcessLookupError:
            pass
        except PermissionError:
            try:
                os.kill(pid, signal.SIGHUP)
            except ProcessLookupError:
                pass
        try:
            os.close(master_fd)
        except OSError:
            pass
        try:
            _, status = os.waitpid(pid, os.WNOHANG)
            if status:
                return os.waitstatus_to_exitcode(status)
        except (ChildProcessError, ValueError):
            pass
        return 0

    async def read_pty() -> None:
        try:
            while not closed.is_set():
                data = await loop.run_in_executor(None, _read_pty_chunk, master_fd)
                if data is None:
                    break
                if data:
                    await websocket.send_json({"t": "d", "data": data.decode("utf-8", errors="replace")})
        except Exception:
            pass
        finally:
            closed.set()
            code = _cleanup_child()
            try:
                await websocket.send_json({"t": "exit", "code": code})
            except Exception:
                pass

    async def write_pty() -> None:
        try:
            while not closed.is_set():
                raw = await websocket.receive_text()
                msg = json.loads(raw)
                kind = msg.get("t")
                if kind == "d":
                    data = msg.get("data", "")
                    if isinstance(data, str) and data:
                        await loop.run_in_executor(None, os.write, master_fd, data.encode("utf-8"))
                elif kind == "resize":
                    _resize_pty(master_fd, int(msg.get("cols", 80)), int(msg.get("rows", 24)))
        except Exception:
            pass
        finally:
            closed.set()
            _cleanup_child()

    await asyncio.gather(read_pty(), write_pty())
