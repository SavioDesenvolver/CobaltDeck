"""Inventário de discos: tipo (HDD, SSD SATA, NVMe, USB), partições e RAID/pools.

Reconhece mdadm, ZFS, Btrfs com vários dispositivos e grupos de volumes LVM.
`build_inventory` é uma função pura (recebe os dados já coletados), o que
permite testar sem ter discos reais.
"""
from __future__ import annotations

import json
import os
import re
import shutil
import subprocess
import threading
import time
from pathlib import Path
from typing import Callable

import psutil

LSBLK_COLUMNS = (
    "NAME,KNAME,PATH,TYPE,SIZE,ROTA,TRAN,MODEL,VENDOR,SERIAL,FSTYPE,MOUNTPOINTS,"
    "PKNAME,LABEL,UUID,RO,HOTPLUG"
)
SKIP_DISK_RE = re.compile(r"^(zram|ram|loop|nbd|zd|dm-|sr|fd)\d*")
ROLE_BY_FSTYPE = {
    "linux_raid_member": "raid",
    "zfs_member": "zfs",
    "LVM2_member": "lvm",
    "crypto_LUKS": "luks",
}
SKIP_MOUNTS = {"[SWAP]", "", None}


# --------------------------------------------------------------------------
# Execução de comandos
# --------------------------------------------------------------------------
def run(cmd: list[str], timeout: float = 6, allow_nonzero: bool = False) -> str | None:
    try:
        result = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout)
    except (OSError, subprocess.SubprocessError):
        return None
    if result.returncode != 0 and not allow_nonzero:
        return None
    return result.stdout


def natural_key(text: str) -> list:
    return [int(p) if p.isdigit() else p for p in re.split(r"(\d+)", text)]


def to_bool(value) -> bool:
    return value in (True, 1, "1", "true", "True")


def to_int(value) -> int:
    try:
        return int(value)
    except (TypeError, ValueError):
        return 0


# --------------------------------------------------------------------------
# Árvore do lsblk
# --------------------------------------------------------------------------
def flatten(devs: list[dict]) -> tuple[dict, dict, dict]:
    """Devolve (nós por kname, pais, filhos). Um dispositivo pode ter vários pais (md, lvm)."""
    nodes: dict[str, dict] = {}
    parents: dict[str, set[str]] = {}
    children: dict[str, list[str]] = {}

    def walk(dev: dict, parent: str | None) -> None:
        key = dev.get("kname") or dev.get("name")
        props = {k: v for k, v in dev.items() if k != "children"}
        props["size"] = to_int(props.get("size"))
        props["rota"] = to_bool(props.get("rota"))
        mounts = props.get("mountpoints")
        if mounts is None:
            mounts = [props.get("mountpoint")]
        props["mountpoints"] = [m for m in mounts if m not in SKIP_MOUNTS]
        nodes.setdefault(key, props)
        if parent:
            parents.setdefault(key, set()).add(parent)
            kids = children.setdefault(parent, [])
            if key not in kids:
                kids.append(key)
        for child in dev.get("children") or []:
            walk(child, key)

    for dev in devs:
        walk(dev, None)
    return nodes, parents, children


def disk_ancestors(key: str, nodes: dict, parents: dict) -> set[str]:
    """Discos físicos acima de um nó (ele mesmo, se for disco)."""
    found: set[str] = set()
    stack, seen = [key], set()
    while stack:
        cur = stack.pop()
        if cur in seen or cur not in nodes:
            continue
        seen.add(cur)
        if nodes[cur].get("type") == "disk":
            found.add(cur)
            continue
        stack.extend(parents.get(cur, ()))
    return found


def descendants(key: str, children: dict) -> list[str]:
    out: list[str] = []
    stack = list(children.get(key, ()))
    while stack:
        cur = stack.pop(0)
        if cur not in out:
            out.append(cur)
            stack.extend(children.get(cur, ()))
    return out


def classify(node: dict) -> tuple[str, str, str]:
    """Devolve (tipo, rótulo, interface). Tipos: nvme, ssd, hdd, usb, virtual."""
    name = node.get("kname", "")
    tran = (node.get("tran") or "").lower()
    ident = f"{node.get('vendor') or ''} {node.get('model') or ''}".lower()
    rota = node.get("rota")
    iface = {"sata": "SATA", "ata": "SATA", "sas": "SAS", "usb": "USB", "nvme": "NVMe", "iscsi": "iSCSI"}.get(tran, tran.upper())

    if name.startswith("nvme") or tran == "nvme":
        return "nvme", "SSD NVMe", "NVMe"
    if tran == "usb":
        return "usb", "USB " + ("HDD" if rota else "SSD"), "USB"
    if name.startswith(("vd", "xvd")) or any(v in ident for v in ("qemu", "vmware", "virtual", "virtio", "msft")):
        return "virtual", "Disco virtual", iface or "Virtual"
    if rota:
        return "hdd", f"HDD {iface}".strip(), iface
    return "ssd", f"SSD {iface}".strip(), iface


# --------------------------------------------------------------------------
# Uso dos sistemas de arquivos
# --------------------------------------------------------------------------
def fs_usage(mountpoint: str) -> dict | None:
    try:
        u = psutil.disk_usage(mountpoint)
    except OSError:
        return None
    return {"path": mountpoint, "used": u.used, "total": u.total}


def mount_usages(keys: list[str], nodes: dict, usage: Callable[[str], dict | None]) -> list[dict]:
    seen: set[str] = set()
    out: list[dict] = []
    for key in keys:
        for mp in nodes.get(key, {}).get("mountpoints", []):
            if mp in seen:
                continue
            seen.add(mp)
            info = usage(mp) or {"path": mp, "used": None, "total": None}
            out.append(info)
    return out


# --------------------------------------------------------------------------
# mdadm
# --------------------------------------------------------------------------
def parse_mdstat(text: str | None) -> dict[str, dict]:
    result: dict[str, dict] = {}
    if not text:
        return result
    current: str | None = None
    for line in text.splitlines():
        head = re.match(r"^(md\w+)\s*:\s*(\w+)\s*(?:\((\w[\w-]*)\)\s*)?(\w+)?\s*(.*)$", line)
        if head:
            current = head.group(1)
            members = []
            for name, idx, flag in re.findall(r"(\w+)\[(\d+)\](?:\((\w)\))?", line):
                members.append({"name": name, "index": int(idx), "faulty": flag == "F", "spare": flag == "S"})
            result[current] = {
                "active": head.group(2) == "active",
                "level": head.group(4) or "",
                "members": members,
                "degraded": False,
                "sync": None,
            }
            continue
        if current is None:
            continue
        status = re.search(r"\[(\d+)/(\d+)\]\s*\[([U_]+)\]", line)
        if status:
            result[current]["degraded"] = "_" in status.group(3)
        action = re.search(r"(resync|recovery|check|reshape)\s*=\s*([\d.]+)%(?:.*?finish=([\d.]+)min)?", line)
        if action:
            result[current]["sync"] = {
                "action": action.group(1),
                "percent": float(action.group(2)),
                "finish_min": float(action.group(3)) if action.group(3) else None,
            }
    return result


# --------------------------------------------------------------------------
# ZFS
# --------------------------------------------------------------------------
_LEAF_TYPES = {"disk", "file"}


def _leaf_paths(vdevs: dict | None) -> list[str]:
    out: list[str] = []
    for name, node in (vdevs or {}).items():
        if node.get("vdev_type") in _LEAF_TYPES:
            out.append(node.get("path") or name)
        else:
            out.extend(_leaf_paths(node.get("vdevs")))
    return out


def parse_zpool_status_json(text: str | None) -> dict[str, dict]:
    if not text:
        return {}
    try:
        data = json.loads(text)
    except ValueError:
        return {}
    result: dict[str, dict] = {}
    for pool_name, pool in (data.get("pools") or {}).items():
        tops = pool.get("vdevs") or {}
        root = tops.get(pool_name)
        if root is None:
            root = next((v for v in tops.values() if v.get("vdev_type") == "root"), {})
        groups: list[dict] = []
        stripe_members: list[str] = []
        for name, node in (root.get("vdevs") or {}).items():
            kind = node.get("vdev_type")
            if kind in _LEAF_TYPES:
                stripe_members.append(node.get("path") or name)
            else:
                groups.append({"name": name, "type": kind, "state": node.get("state"),
                               "members": _leaf_paths(node.get("vdevs"))})
        if stripe_members:
            groups.append({"name": "stripe", "type": "stripe", "state": None, "members": stripe_members})
        scan = pool.get("scan_stats") or {}
        scan_pct = None
        examined, total = to_int(scan.get("examined")), to_int(scan.get("to_examine"))
        if str(scan.get("state", "")).upper() == "SCANNING" and total:
            scan_pct = round(100 * examined / total, 1)
        result[pool_name] = {
            "state": pool.get("state"),
            "vdevs": groups,
            "scan": {"action": str(scan.get("function", "")).lower(), "percent": scan_pct} if scan_pct is not None else None,
        }
    return result


def parse_zpool_list(text: str | None) -> dict[str, dict]:
    result: dict[str, dict] = {}
    for line in (text or "").splitlines():
        cols = line.split("\t")
        if len(cols) >= 5:
            result[cols[0]] = {"size": to_int(cols[1]), "alloc": to_int(cols[2]), "free": to_int(cols[3]), "health": cols[4]}
    return result


def parse_zfs_list(text: str | None) -> dict[str, dict]:
    result: dict[str, dict] = {}
    for line in (text or "").splitlines():
        cols = line.split("\t")
        if len(cols) >= 4:
            result[cols[0]] = {"used": to_int(cols[1]), "avail": to_int(cols[2]), "mountpoint": cols[3]}
    return result


def collect_zfs() -> dict | None:
    if not shutil.which("zpool"):
        return None
    pools = parse_zpool_list(run(["zpool", "list", "-Hp", "-o", "name,size,alloc,free,health"]))
    if not pools:
        return None
    return {
        "list": pools,
        "topology": parse_zpool_status_json(run(["zpool", "status", "-j", "-P"], timeout=10)),
        "datasets": parse_zfs_list(run(["zfs", "list", "-Hp", "-d", "0", "-o", "name,used,avail,mountpoint"])),
    }


# --------------------------------------------------------------------------
# LVM
# --------------------------------------------------------------------------
def collect_lvm() -> dict | None:
    if not shutil.which("pvs"):
        return None
    pvs = run(["pvs", "--noheadings", "--separator", "|", "--units", "b", "--nosuffix", "-o", "pv_name,vg_name"])
    vgs = run(["vgs", "--noheadings", "--separator", "|", "--units", "b", "--nosuffix", "-o", "vg_name,vg_size,vg_free"])
    if not pvs or not vgs:
        return None
    pv_map: dict[str, list[str]] = {}
    for line in pvs.splitlines():
        cols = [c.strip() for c in line.split("|")]
        if len(cols) >= 2 and cols[1]:
            pv_map.setdefault(cols[1], []).append(cols[0])
    groups: dict[str, dict] = {}
    for line in vgs.splitlines():
        cols = [c.strip() for c in line.split("|")]
        if len(cols) >= 3:
            groups[cols[0]] = {"size": to_int(cols[1].split(".")[0]), "free": to_int(cols[2].split(".")[0]),
                               "pvs": pv_map.get(cols[0], [])}
    return groups


# --------------------------------------------------------------------------
# Temperatura e saúde
# --------------------------------------------------------------------------
def hwmon_temperature(kname: str) -> float | None:
    base = Path("/sys/block") / kname / "device"
    for pattern in ("hwmon*/temp1_input", "hwmon/hwmon*/temp1_input"):
        for path in base.glob(pattern):
            try:
                return round(int(path.read_text()) / 1000, 1)
            except (OSError, ValueError):
                continue
    return None


class SmartCache(threading.Thread):
    """Lê o SMART de tempos em tempos (sem acordar discos em repouso)."""

    def __init__(self, interval: float = 600) -> None:
        super().__init__(daemon=True, name="smart")
        self.interval = interval
        self.enabled = shutil.which("smartctl") is not None
        self.data: dict[str, dict] = {}
        self._disks: list[str] = []
        self._wake = threading.Event()

    def set_disks(self, knames: list[str]) -> None:
        if knames != self._disks:
            self._disks = list(knames)
            self._wake.set()

    @staticmethod
    def parse(text: str | None) -> dict | None:
        if not text:
            return None
        try:
            info = json.loads(text)
        except ValueError:
            return None
        status = info.get("smart_status") or {}
        temp = (info.get("temperature") or {}).get("current")
        hours = (info.get("power_on_time") or {}).get("hours")
        if temp is None:
            temp = (info.get("nvme_smart_health_information_log") or {}).get("temperature")
        return {
            "health": None if "passed" not in status else ("ok" if status["passed"] else "fail"),
            "temp": temp,
            "hours": hours,
        }

    def run(self) -> None:
        while True:
            for kname in list(self._disks):
                out = run(["smartctl", "-j", "-H", "-A", "-n", "standby", f"/dev/{kname}"], timeout=20, allow_nonzero=True)
                parsed = self.parse(out)
                if parsed:
                    self.data[kname] = parsed
            self._wake.wait(self.interval)
            self._wake.clear()


# --------------------------------------------------------------------------
# Montagem do inventário
# --------------------------------------------------------------------------
def _pool_state(health: str | None, degraded: bool = False, syncing: bool = False) -> str:
    health = (health or "").upper()
    if health in ("FAULTED", "UNAVAIL", "REMOVED"):
        return "faulty"
    if health in ("OFFLINE",):
        return "offline"
    if health == "DEGRADED" or degraded:
        return "degraded"
    if syncing:
        return "syncing"
    if health in ("ONLINE", ""):
        return "online"
    return "unknown"


def _zfs_level(vdevs: list[dict]) -> str:
    kinds = [v["type"] for v in vdevs] or ["?"]
    uniq = set(kinds)
    if uniq == {"stripe"}:
        return "Stripe"
    if len(uniq) == 1:
        label = kinds[0]
        return label if len(kinds) == 1 else f"{label} ×{len(kinds)}"
    return "misto"


def build_inventory(
    devs: list[dict],
    *,
    md: dict | None = None,
    zfs: dict | None = None,
    lvm: dict | None = None,
    usage: Callable[[str], dict | None] = fs_usage,
    extras: Callable[[str], dict] = lambda _k: {},
    resolve: Callable[[str], str] = os.path.realpath,
) -> dict:
    nodes, parents, children = flatten(devs)
    md = md or {}

    # ---- discos físicos ---------------------------------------------------
    disks: dict[str, dict] = {}
    for key, node in nodes.items():
        if node.get("type") != "disk" or SKIP_DISK_RE.match(key):
            continue
        kind, label, iface = classify(node)
        entries: list[dict] = []
        sources = [key] + [c for c in children.get(key, []) if nodes[c].get("type") == "part"]
        for src in sources:
            n = nodes[src]
            if not (n.get("fstype") or n.get("mountpoints")) and src == key:
                continue
            role = ROLE_BY_FSTYPE.get(n.get("fstype") or "")
            mounts: list[dict] = []
            if role not in ("raid", "zfs"):
                mounts = mount_usages([src] + descendants(src, children), nodes, usage)
            entries.append({
                "name": src,
                "size": n["size"] if src != key else None,
                "fstype": n.get("fstype"),
                "label": n.get("label"),
                "role": role,
                "mounts": mounts,
            })
        used = sum(m["used"] or 0 for e in entries for m in e["mounts"])
        total = sum(m["total"] or 0 for e in entries for m in e["mounts"])
        disks[key] = {
            "id": key,
            "path": node.get("path") or f"/dev/{key}",
            "kind": kind,
            "kind_label": label,
            "iface": iface,
            "model": " ".join(filter(None, [(node.get("vendor") or "").strip(), (node.get("model") or "").strip()])) or None,
            "serial": node.get("serial"),
            "size": node["size"],
            "removable": to_bool(node.get("hotplug")),
            "readonly": to_bool(node.get("ro")),
            "partitions": entries,
            "fs_used": used if total else None,
            "fs_total": total or None,
            "pools": [],
            **extras(key),
        }

    pools: list[dict] = []

    def attach(pool_id: str, members: set[str], roles: dict[str, str] | None = None, vdev: dict[str, str] | None = None) -> list[str]:
        ids = sorted((m for m in members if m in disks), key=natural_key)
        for d in ids:
            disks[d]["pools"].append({
                "id": pool_id,
                "role": (roles or {}).get(d, "active"),
                "vdev": (vdev or {}).get(d),
            })
        return ids

    # ---- mdadm ------------------------------------------------------------
    for key, node in nodes.items():
        kind = node.get("type") or ""
        if not (kind.startswith("raid") or kind in ("linear", "md")):
            continue
        info = md.get(key, {})
        members = disk_ancestors(key, nodes, parents)
        roles: dict[str, str] = {}
        for m in info.get("members", []):
            if m["name"] in nodes:
                for d in disk_ancestors(m["name"], nodes, parents):
                    members.add(d)
                    roles[d] = "faulty" if m["faulty"] else ("spare" if m["spare"] else "active")
        mounts = mount_usages([key] + descendants(key, children), nodes, usage)
        sync = info.get("sync")
        pool_id = f"md:{key}"
        ids = attach(pool_id, members, roles)
        degraded = bool(info.get("degraded")) or any(r == "faulty" for r in roles.values())
        level = (info.get("level") or kind).upper() or "RAID"
        pools.append({
            "id": pool_id, "type": "mdadm", "type_label": "RAID por software (mdadm)",
            "name": key, "level": level,
            "state": _pool_state(None, degraded, bool(sync)),
            "sync": sync,
            "size": node["size"],
            "used": mounts[0]["used"] if mounts else None,
            "total": mounts[0]["total"] if mounts else None,
            "mountpoint": mounts[0]["path"] if mounts else None,
            "members": ids, "vdevs": [], "datasets": [],
        })

    # ---- ZFS --------------------------------------------------------------
    if zfs:
        for name, summary in zfs["list"].items():
            topo = zfs.get("topology", {}).get(name, {})
            vdev_of: dict[str, str] = {}
            roles = {}
            members: set[str] = set()
            vdevs_out: list[dict] = []
            for group in topo.get("vdevs", []):
                group_disks: list[str] = []
                for path in group["members"]:
                    kname = os.path.basename(resolve(path))
                    for d in disk_ancestors(kname, nodes, parents):
                        members.add(d)
                        vdev_of[d] = group["name"]
                        group_disks.append(d)
                vdevs_out.append({"name": group["name"], "type": group["type"], "state": group["state"],
                                  "disks": sorted(set(group_disks), key=natural_key)})
            if not topo:  # sem `zpool status -j`: usa o rótulo das partições
                for key, node in nodes.items():
                    if node.get("fstype") == "zfs_member" and node.get("label") == name:
                        members |= disk_ancestors(key, nodes, parents)
            root = zfs.get("datasets", {}).get(name, {})
            used = root.get("used", summary["alloc"])
            total = root["used"] + root["avail"] if root else summary["size"]
            scan = topo.get("scan")
            pool_id = f"zfs:{name}"
            ids = attach(pool_id, members, roles, vdev_of)
            health = summary["health"]
            pools.append({
                "id": pool_id, "type": "zfs", "type_label": "Pool ZFS",
                "name": name, "level": _zfs_level(topo.get("vdevs", [])) if topo else "ZFS",
                "state": _pool_state(health, False, bool(scan)),
                "sync": scan,
                "size": summary["size"], "used": used, "total": total,
                "mountpoint": root.get("mountpoint") if root.get("mountpoint", "").startswith("/") else None,
                "members": ids, "vdevs": vdevs_out, "datasets": [],
            })

    # ---- Btrfs com vários dispositivos ------------------------------------
    by_uuid: dict[str, list[str]] = {}
    for key, node in nodes.items():
        if node.get("fstype") == "btrfs" and node.get("uuid"):
            by_uuid.setdefault(node["uuid"], []).append(key)
    for uuid, keys in by_uuid.items():
        if len(keys) < 2:
            continue
        members: set[str] = set()
        for k in keys:
            members |= disk_ancestors(k, nodes, parents)
        mounts = mount_usages(keys, nodes, usage)
        pool_id = f"btrfs:{uuid[:8]}"
        ids = attach(pool_id, members)
        label = nodes[keys[0]].get("label") or uuid[:8]
        pools.append({
            "id": pool_id, "type": "btrfs", "type_label": "Btrfs com vários discos",
            "name": label, "level": "Btrfs",
            "state": "online", "sync": None,
            "size": sum(nodes[k]["size"] for k in keys),
            "used": mounts[0]["used"] if mounts else None,
            "total": mounts[0]["total"] if mounts else None,
            "mountpoint": mounts[0]["path"] if mounts else None,
            "members": ids, "vdevs": [], "datasets": [],
        })

    # ---- LVM (só grupos que atravessam mais de um disco) -------------------
    for vg, info in (lvm or {}).items():
        members: set[str] = set()
        for pv in info["pvs"]:
            members |= disk_ancestors(os.path.basename(resolve(pv)), nodes, parents)
        if len(members) < 2:
            continue
        pool_id = f"lvm:{vg}"
        ids = attach(pool_id, members)
        pools.append({
            "id": pool_id, "type": "lvm", "type_label": "Grupo de volumes LVM",
            "name": vg, "level": "LVM",
            "state": "online", "sync": None,
            "size": info["size"], "used": info["size"] - info["free"], "total": info["size"],
            "mountpoint": None,
            "members": ids, "vdevs": [], "datasets": [],
        })

    pools.sort(key=lambda p: natural_key(p["name"]))
    ordered = sorted(disks.values(), key=lambda d: natural_key(d["id"]))
    return {"disks": ordered, "pools": pools, "ts": time.time()}


# --------------------------------------------------------------------------
# Serviço com cache curto
# --------------------------------------------------------------------------
class InventoryService:
    def __init__(self, ttl: float = 3.0) -> None:
        self.ttl = ttl
        self._lock = threading.Lock()
        self._cache: dict | None = None
        self._stamp = 0.0
        self.smart = SmartCache()
        self._smart_started = False

    def _extras(self, kname: str) -> dict:
        smart = self.smart.data.get(kname, {})
        temp = hwmon_temperature(kname)
        if temp is None:
            temp = smart.get("temp")
        return {"temp": temp, "health": smart.get("health"), "power_on_hours": smart.get("hours")}

    def get(self) -> dict:
        with self._lock:
            if self._cache and time.monotonic() - self._stamp < self.ttl:
                return self._cache
            fixture = os.environ.get("PANEL_MOCK_DISKS")  # só para desenvolvimento e testes visuais
            if fixture:
                data = json.loads(Path(fixture).read_text())
                inv = build_inventory(
                    data["lsblk"], md=parse_mdstat(data.get("mdstat")),
                    zfs={"list": parse_zpool_list(data["zpool_list"]), "topology": parse_zpool_status_json(data["zpool_status"]),
                         "datasets": parse_zfs_list(data["zfs_list"])} if data.get("zpool_list") else None,
                    usage=lambda path: {"path": path, "used": 120_000_000_000, "total": 400_000_000_000},
                    resolve=lambda path: path,
                )
                for d in inv["disks"]:
                    d["temp"] = 38.0 if d["kind"] != "hdd" else 41.0
                    d["health"] = "ok"
                self._cache, self._stamp = inv, time.monotonic()
                return inv
            raw = run(["lsblk", "-J", "-b", "-o", LSBLK_COLUMNS])
            if raw is None:
                return {"disks": [], "pools": [], "ts": time.time(), "error": "Não foi possível executar o lsblk."}
            try:
                devs = json.loads(raw).get("blockdevices", [])
            except ValueError:
                return {"disks": [], "pools": [], "ts": time.time(), "error": "Resposta inválida do lsblk."}
            try:
                mdstat = parse_mdstat(Path("/proc/mdstat").read_text())
            except OSError:
                mdstat = {}
            inv = build_inventory(devs, md=mdstat, zfs=collect_zfs(), lvm=collect_lvm(), extras=self._extras)
            if self.smart.enabled:
                self.smart.set_disks([d["id"] for d in inv["disks"]])
                if not self._smart_started:
                    self._smart_started = True
                    self.smart.start()
            self._cache, self._stamp = inv, time.monotonic()
            return inv
