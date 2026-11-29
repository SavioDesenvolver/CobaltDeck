"""Testes do inventário de discos com dados de exemplo (sem discos reais)."""
import json

from app.collectors import disks
from app.collectors.netproc import parse_ss

MD_MOUNT = "/srv/dados"


def _md(name="md0", level="raid1"):
    return {
        "name": name, "kname": name, "path": f"/dev/{name}", "type": level, "size": 4000000000000,
        "rota": False, "mountpoints": [MD_MOUNT], "fstype": "ext4",
    }


def lsblk_sample():
    def part(name, size, fstype=None, mounts=None, label=None, uuid=None, children=None):
        return {"name": name, "kname": name, "path": f"/dev/{name}", "type": "part", "size": size, "rota": False,
                "fstype": fstype, "mountpoints": mounts or [None], "label": label, "uuid": uuid,
                "children": children or []}

    def disk(name, size, rota, tran, model, children, vendor=None):
        return {"name": name, "kname": name, "path": f"/dev/{name}", "type": "disk", "size": size, "rota": rota,
                "tran": tran, "model": model, "vendor": vendor, "serial": "SN" + name, "fstype": None,
                "mountpoints": [None], "hotplug": tran == "usb", "ro": False, "children": children}

    return [
        disk("nvme0n1", 500000000000, False, "nvme", "Samsung 980", [
            part("nvme0n1p1", 512000000, "vfat", ["/boot/efi"]),
            part("nvme0n1p2", 499000000000, "ext4", ["/"]),
        ]),
        disk("sda", 4000000000000, True, "sata", "ST4000VN006", [part("sda1", 4000000000000, "linux_raid_member", children=[_md()])], "ATA"),
        disk("sdb", 4000000000000, True, "sata", "ST4000VN006", [part("sdb1", 4000000000000, "linux_raid_member", children=[_md()])], "ATA"),
        disk("sdc", 2000000000000, False, "sata", "CT2000MX500", [part("sdc1", 2000000000000, "zfs_member", label="tank")]),
        disk("sdd", 2000000000000, False, "sata", "CT2000MX500", [part("sdd1", 2000000000000, "zfs_member", label="tank")]),
        disk("sde", 1000000000000, True, "usb", "My Passport", [part("sde1", 1000000000000, "ntfs", ["/mnt/usb"])], "WD"),
        {"name": "zram0", "kname": "zram0", "type": "disk", "size": 1, "rota": False, "mountpoints": ["[SWAP]"]},
    ]


MDSTAT = """Personalities : [raid1]
md0 : active raid1 sdb1[1] sda1[0]
      3906886464 blocks super 1.2 [2/2] [UU]
      [=>...................]  resync = 12.6% (492000000/3906886464) finish=312.5min speed=100000K/sec

unused devices: <none>
"""

ZPOOL_STATUS = json.dumps({"pools": {"tank": {"name": "tank", "state": "ONLINE", "vdevs": {"tank": {
    "name": "tank", "vdev_type": "root", "vdevs": {"mirror-0": {"name": "mirror-0", "vdev_type": "mirror", "state": "ONLINE", "vdevs": {
        "/dev/sdc1": {"vdev_type": "disk", "path": "/dev/sdc1"},
        "/dev/sdd1": {"vdev_type": "disk", "path": "/dev/sdd1"}}}}}}}}})


def usage(path):
    return {"path": path, "used": 100, "total": 400}


def test_kinds_and_standalone():
    inv = disks.build_inventory(lsblk_sample(), usage=usage)
    by_id = {d["id"]: d for d in inv["disks"]}
    assert "zram0" not in by_id
    assert by_id["nvme0n1"]["kind"] == "nvme" and by_id["nvme0n1"]["kind_label"] == "SSD NVMe"
    assert by_id["sda"]["kind"] == "hdd" and by_id["sda"]["kind_label"] == "HDD SATA"
    assert by_id["sdc"]["kind"] == "ssd" and by_id["sdc"]["kind_label"] == "SSD SATA"
    assert by_id["sde"]["kind"] == "usb"
    assert by_id["nvme0n1"]["pools"] == []
    assert by_id["nvme0n1"]["fs_total"] == 800


def test_mdadm_pool():
    inv = disks.build_inventory(lsblk_sample(), md=disks.parse_mdstat(MDSTAT), usage=usage)
    pool = next(p for p in inv["pools"] if p["id"] == "md:md0")
    assert pool["members"] == ["sda", "sdb"]
    assert pool["level"] == "RAID1"
    assert pool["state"] == "syncing" and pool["sync"]["percent"] == 12.6
    assert pool["mountpoint"] == MD_MOUNT and pool["used"] == 100


def test_mdadm_degraded():
    text = MDSTAT.replace("[UU]", "[U_]").replace("resync = 12.6%", "")
    inv = disks.build_inventory(lsblk_sample(), md=disks.parse_mdstat(text), usage=usage)
    pool = next(p for p in inv["pools"] if p["id"] == "md:md0")
    assert pool["state"] == "degraded"


def test_zfs_pool():
    zfs = {
        "list": disks.parse_zpool_list("tank\t4000000000000\t1000000000000\t3000000000000\tONLINE\n"),
        "topology": disks.parse_zpool_status_json(ZPOOL_STATUS),
        "datasets": disks.parse_zfs_list("tank\t900000000000\t1900000000000\t/tank\n"),
    }
    inv = disks.build_inventory(lsblk_sample(), zfs=zfs, usage=usage, resolve=lambda p: p)
    pool = next(p for p in inv["pools"] if p["id"] == "zfs:tank")
    assert pool["members"] == ["sdc", "sdd"]
    assert pool["level"] == "mirror"
    assert pool["total"] == 2800000000000 and pool["mountpoint"] == "/tank"
    assert pool["vdevs"][0]["disks"] == ["sdc", "sdd"]
    sdc = next(d for d in inv["disks"] if d["id"] == "sdc")
    assert sdc["pools"][0]["vdev"] == "mirror-0"


def test_new_disk_is_picked_up():
    sample = lsblk_sample()
    base = len(disks.build_inventory(sample, usage=usage)["disks"])
    sample.append({"name": "sdf", "kname": "sdf", "type": "disk", "size": 8000000000000, "rota": True,
                   "tran": "sata", "model": "WD80", "mountpoints": [None], "children": []})
    assert len(disks.build_inventory(sample, usage=usage)["disks"]) == base + 1


def test_parse_ss():
    text = (
        "ESTAB 0 0 10.0.0.5:22 10.0.0.9:51234 users:((\"sshd\",pid=812,fd=4))\n"
        "\t cubic wscale:7,7 bytes_sent:1000 bytes_acked:1000 bytes_received:5000 segs_out:10\n"
        "ESTAB 0 0 [::ffff:10.0.0.5]:443 [::ffff:8.8.8.8]:40000\n"
        "\t cubic bytes_sent:1 bytes_received:2\n"
    )
    conns = parse_ss(text)
    assert len(conns) == 2
    assert conns[0]["pid"] == 812 and conns[0]["comm"] == "sshd"
    assert conns[0]["sent"] == 1000 and conns[0]["recv"] == 5000
    assert conns[0]["rip"] == "10.0.0.9" and conns[0]["rport"] == 51234
    assert conns[1]["pid"] is None and conns[1]["rip"] == "::ffff:8.8.8.8"


def test_smart_parse():
    out = json.dumps({"smart_status": {"passed": True}, "temperature": {"current": 34}, "power_on_time": {"hours": 1200}})
    assert disks.SmartCache.parse(out) == {"health": "ok", "temp": 34, "hours": 1200}
