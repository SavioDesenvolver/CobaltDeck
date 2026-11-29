"""Autenticação via PAM (usuários do Debian) e sessões em memória."""
from __future__ import annotations

import grp
import hmac
import logging
import os
import pwd
import secrets
import threading
import time

log = logging.getLogger("painel.auth")

COOKIE = "painel_session"
SESSION_TTL = 12 * 3600
MAX_FAILS = 5
LOCKOUT_SECONDS = 60


def _dev_credentials() -> tuple[str, str] | None:
    raw = os.environ.get("PANEL_DEV_AUTH", "")
    if ":" not in raw:
        return None
    user, _, password = raw.partition(":")
    log.warning("PANEL_DEV_AUTH ativo: login de desenvolvimento, não use em produção")
    return user, password


_DEV = _dev_credentials()


def _in_allowed_group(username: str) -> bool:
    allowed = {g.strip() for g in os.environ.get("PANEL_ALLOWED_GROUPS", "sudo,root,wheel").split(",") if g.strip()}
    if not allowed:
        return True
    try:
        entry = pwd.getpwnam(username)
    except KeyError:
        return False
    if entry.pw_uid == 0:
        return True
    try:
        names = {grp.getgrgid(gid).gr_name for gid in os.getgrouplist(username, entry.pw_gid)}
    except (KeyError, OSError):
        return False
    return bool(allowed & names)


def authenticate(username: str, password: str) -> str:
    """Devolve "ok", "bad" (usuário ou senha errados) ou "forbidden" (senha certa, mas fora dos grupos permitidos)."""
    if not username or not password or len(username) > 64 or len(password) > 1024:
        return "bad"
    if _DEV is not None:
        ok_user = hmac.compare_digest(username.encode(), _DEV[0].encode())
        ok_pass = hmac.compare_digest(password.encode(), _DEV[1].encode())
        return "ok" if ok_user and ok_pass else "bad"
    try:
        import pam  # type: ignore
    except ImportError:
        log.error("python-pam não está instalado")
        return "bad"
    service = os.environ.get("PANEL_PAM_SERVICE", "login")
    try:
        client = pam.pam()
        ok = bool(client.authenticate(username, password, service=service))
    except Exception:  # noqa: BLE001 - qualquer falha do PAM significa acesso negado
        log.exception("Falha ao consultar o PAM")
        return "bad"
    if not ok:
        log.warning("Login recusado para %r: o PAM negou (%s)", username, getattr(client, "reason", "sem motivo"))
        return "bad"
    if not _in_allowed_group(username):
        allowed = os.environ.get("PANEL_ALLOWED_GROUPS", "sudo,root,wheel")
        log.warning("Login recusado para %r: senha correta, mas o usuário não está nos grupos permitidos (%s)", username, allowed)
        return "forbidden"
    return "ok"


def check_password(username: str, password: str) -> bool:
    return authenticate(username, password) == "ok"


class Throttle:
    """Bloqueia temporariamente um IP após muitas tentativas erradas."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._state: dict[str, tuple[int, float]] = {}

    def locked_for(self, ip: str) -> int:
        with self._lock:
            fails, until = self._state.get(ip, (0, 0.0))
            remaining = until - time.monotonic()
            return int(remaining) + 1 if remaining > 0 else 0

    def failure(self, ip: str) -> None:
        with self._lock:
            fails, until = self._state.get(ip, (0, 0.0))
            fails += 1
            if fails >= MAX_FAILS:
                until = time.monotonic() + LOCKOUT_SECONDS
                fails = 0
            self._state[ip] = (fails, until)

    def success(self, ip: str) -> None:
        with self._lock:
            self._state.pop(ip, None)


class Sessions:
    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._items: dict[str, tuple[str, float]] = {}

    def create(self, user: str) -> str:
        token = secrets.token_urlsafe(32)
        with self._lock:
            self._purge()
            self._items[token] = (user, time.monotonic() + SESSION_TTL)
        return token

    def get(self, token: str | None) -> str | None:
        if not token:
            return None
        with self._lock:
            item = self._items.get(token)
            if not item:
                return None
            user, expires = item
            if expires < time.monotonic():
                del self._items[token]
                return None
            self._items[token] = (user, time.monotonic() + SESSION_TTL)
            return user

    def delete(self, token: str | None) -> None:
        if token:
            with self._lock:
                self._items.pop(token, None)

    def _purge(self) -> None:
        now = time.monotonic()
        for key in [k for k, (_, exp) in self._items.items() if exp < now]:
            del self._items[key]


sessions = Sessions()
throttle = Throttle()
