//! Inventário de discos — port de `app/collectors/disks.py`.
//!
//! Reconhece mdadm, ZFS, Btrfs multidisco e LVM. `build_inventory` é pura
//! (recebe dados já coletados), então os testes rodam sem discos reais.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{json, Map, Value};

pub const LSBLK_COLUMNS: &str = "NAME,KNAME,PATH,TYPE,SIZE,ROTA,TRAN,MODEL,VENDOR,SERIAL,FSTYPE,MOUNTPOINTS,PKNAME,LABEL,UUID,RO,HOTPLUG";

/// Equivale a subprocess.run(timeout=N) do Python: drena os pipes durante a
/// espera, aborta no timeout (comando pendurado vira None) e, opcionalmente,
/// aceita código de saída diferente de zero (ex.: zpool em pool degradada).
fn run(cmd: &[&str], timeout: Duration, allow_nonzero: bool) -> Option<String> {
    use std::process::{Command, Stdio};
    let mut child = Command::new(cmd[0]).args(&cmd[1..])
        .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().ok()?;
    let t_out = crate::ipmi::drena_pipe(child.stdout.take());
    let t_err = crate::ipmi::drena_pipe(child.stderr.take());
    let ini = std::time::Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if ini.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(_) => return None,
        }
    };
    let saida = t_out.join().ok()?;
    let _ = t_err.join();
    if !status.success() && !allow_nonzero {
        return None;
    }
    Some(saida)
}

// --------------------------------------------------------------------------
// Chave de ordenação natural (sda2 < sda10) e conversões
// --------------------------------------------------------------------------
#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub enum NatPart {
    Num(u64),
    Txt(String),
}

pub fn natural_key(text: &str) -> Vec<NatPart> {
    static SPLIT: OnceLock<Regex> = OnceLock::new();
    let split = SPLIT.get_or_init(|| Regex::new(r"(\d+)").unwrap());
    let mut parts: Vec<NatPart> = Vec::new();
    let mut last = 0usize;
    for m in split.find_iter(text) {
        if m.start() > last {
            parts.push(NatPart::Txt(text[last..m.start()].to_string()));
        }
        parts.push(NatPart::Num(m.as_str().parse().unwrap_or(0)));
        last = m.end();
    }
    if last < text.len() {
        parts.push(NatPart::Txt(text[last..].to_string()));
    }
    parts
}

fn to_bool(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64() == Some(1),
        Some(Value::String(s)) => matches!(s.as_str(), "1" | "true" | "True"),
        _ => false,
    }
}

fn to_int(v: Option<&Value>) -> u64 {
    match v {
        Some(Value::Number(n)) => n.as_u64().or_else(|| n.as_f64().map(|f| f as u64)).unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

// --------------------------------------------------------------------------
// Árvore do lsblk
// --------------------------------------------------------------------------
pub type Nodes = HashMap<String, Map<String, Value>>;
pub type Parents = HashMap<String, BTreeSet<String>>;
pub type Children = HashMap<String, Vec<String>>;

pub fn flatten(devs: &[Value]) -> (Nodes, Parents, Children) {
    let mut nodes: Nodes = HashMap::new();
    let mut parents: Parents = HashMap::new();
    let mut children: Children = HashMap::new();

    fn walk(
        dev: &Value,
        parent: Option<&str>,
        nodes: &mut Nodes,
        parents: &mut Parents,
        children: &mut Children,
    ) {
        let obj = match dev.as_object() {
            Some(o) => o,
            None => return,
        };
        let key = obj.get("kname").or_else(|| obj.get("name"))
            .and_then(|v| v.as_str()).unwrap_or("").to_string();
        if key.is_empty() {
            return;
        }
        let mut props = obj.clone();
        props.remove("children");
        props.insert("size".into(), json!(to_int(props.get("size"))));
        props.insert("rota".into(), json!(to_bool(props.get("rota"))));
        let mounts = match props.get("mountpoints") {
            Some(Value::Array(a)) => a.clone(),
            _ => vec![props.get("mountpoint").cloned().unwrap_or(Value::Null)],
        };
        let clean: Vec<Value> = mounts.into_iter()
            .filter(|m| !m.is_null() && m.as_str().map(|s| !s.is_empty() && s != "[SWAP]").unwrap_or(false))
            .collect();
        props.insert("mountpoints".into(), json!(clean));
        nodes.entry(key.clone()).or_insert(props);
        if let Some(p) = parent {
            parents.entry(key.clone()).or_default().insert(p.to_string());
            let kids = children.entry(p.to_string()).or_default();
            if !kids.contains(&key) {
                kids.push(key.clone());
            }
        }
        if let Some(kids) = dev.get("children").and_then(|c| c.as_array()) {
            for child in kids {
                walk(child, Some(&key), nodes, parents, children);
            }
        }
    }

    for dev in devs {
        walk(dev, None, &mut nodes, &mut parents, &mut children);
    }
    (nodes, parents, children)
}

pub fn disk_ancestors(key: &str, nodes: &Nodes, parents: &Parents) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let mut stack: Vec<&str> = vec![key];
    let mut seen: HashSet<&str> = HashSet::new();
    while let Some(cur) = stack.pop() {
        if seen.contains(cur) {
            continue;
        }
        seen.insert(cur);
        let Some(node) = nodes.get(cur) else { continue };
        if node.get("type").and_then(|t| t.as_str()) == Some("disk") {
            found.insert(cur.to_string());
            continue;
        }
        if let Some(ps) = parents.get(cur) {
            for p in ps {
                stack.push(p.as_str());
            }
        }
    }
    found
}

pub fn descendants(key: &str, children: &Children) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut queue: VecDeque<String> = children.get(key).cloned().unwrap_or_default().into();
    while let Some(cur) = queue.pop_front() {
        if out.contains(&cur) {
            continue;
        }
        out.push(cur.clone());
        if let Some(kids) = children.get(&cur) {
            for k in kids {
                queue.push_back(k.clone());
            }
        }
    }
    out
}

pub fn classify(node: &Map<String, Value>) -> (String, String, String) {
    let name = node.get("kname").and_then(|v| v.as_str()).unwrap_or("");
    let tran = node.get("tran").and_then(|v| v.as_str()).unwrap_or("").to_lowercase();
    let ident = format!(
        "{} {}",
        node.get("vendor").and_then(|v| v.as_str()).unwrap_or(""),
        node.get("model").and_then(|v| v.as_str()).unwrap_or("")
    ).to_lowercase();
    let rota = node.get("rota").and_then(|v| v.as_bool()).unwrap_or(false);
    let iface = match tran.as_str() {
        "sata" | "ata" => "SATA", "sas" => "SAS", "usb" => "USB",
        "nvme" => "NVMe", "iscsi" => "iSCSI",
        other => other.to_uppercase().leak() as &str,
    }.to_string();

    if name.starts_with("nvme") || tran == "nvme" {
        return ("nvme".into(), "SSD NVMe".into(), "NVMe".into());
    }
    if tran == "usb" {
        return ("usb".into(), format!("USB {}", if rota { "HDD" } else { "SSD" }), "USB".into());
    }
    if name.starts_with("vd") || name.starts_with("xvd")
        || ["qemu", "vmware", "virtual", "virtio", "msft"].iter().any(|v| ident.contains(v))
    {
        let iface2 = if iface.is_empty() { "Virtual".to_string() } else { iface };
        return ("virtual".into(), "Disco virtual".into(), iface2);
    }
    if rota {
        return ("hdd".into(), format!("HDD {iface}").trim().to_string(), iface);
    }
    ("ssd".into(), format!("SSD {iface}").trim().to_string(), iface)
}

// --------------------------------------------------------------------------
// Uso dos sistemas de arquivos (statvfs, como psutil.disk_usage)
// --------------------------------------------------------------------------
pub fn fs_usage(mountpoint: &str) -> Option<Value> {
    let c = std::ffi::CString::new(mountpoint).ok()?;
    unsafe {
        let mut st: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c.as_ptr(), &mut st) != 0 {
            return None;
        }
        let frsize = st.f_frsize as u64;
        let total = st.f_blocks as u64 * frsize;
        let used = st.f_blocks.saturating_sub(st.f_bfree) as u64 * frsize;
        Some(json!({ "path": mountpoint, "used": used, "total": total }))
    }
}

pub fn mount_usages(keys: &[String], nodes: &Nodes, usage: &dyn Fn(&str) -> Option<Value>) -> Vec<Value> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for key in keys {
        let Some(node) = nodes.get(key) else { continue };
        let Some(mps) = node.get("mountpoints").and_then(|m| m.as_array()) else { continue };
        for mp in mps {
            let Some(mp) = mp.as_str() else { continue };
            if !seen.insert(mp.to_string()) {
                continue;
            }
            let info = usage(mp).unwrap_or_else(|| json!({ "path": mp, "used": null, "total": null }));
            out.push(info);
        }
    }
    out
}

// --------------------------------------------------------------------------
// mdadm
// --------------------------------------------------------------------------
pub fn parse_mdstat(text: Option<&str>) -> HashMap<String, Value> {
    let mut result: HashMap<String, Value> = HashMap::new();
    let Some(text) = text else { return result };
    static HEAD: OnceLock<Regex> = OnceLock::new();
    static MEMBERS: OnceLock<Regex> = OnceLock::new();
    static STATUS: OnceLock<Regex> = OnceLock::new();
    static ACTION: OnceLock<Regex> = OnceLock::new();
    let head = HEAD.get_or_init(|| Regex::new(r"^(md\w+)\s*:\s*(\w+)\s*(?:\((\w[\w-]*)\)\s*)?(\w+)?\s*(.*)$").unwrap());
    let members_re = MEMBERS.get_or_init(|| Regex::new(r"(\w+)\[(\d+)\](?:\((\w)\))?").unwrap());
    let status_re = STATUS.get_or_init(|| Regex::new(r"\[(\d+)/(\d+)\]\s*\[([U_]+)\]").unwrap());
    let action_re = ACTION.get_or_init(|| Regex::new(r"(resync|recovery|check|reshape)\s*=\s*([\d.]+)%(?:.*?finish=([\d.]+)min)?").unwrap());

    let mut current: Option<String> = None;
    for line in text.lines() {
        if let Some(h) = head.captures(line) {
            let name = h.get(1).unwrap().as_str().to_string();
            let mut members = Vec::new();
            for m in members_re.captures_iter(line) {
                let flag = m.get(3).map(|f| f.as_str()).unwrap_or("");
                members.push(json!({
                    "name": m.get(1).unwrap().as_str(),
                    "index": m.get(2).unwrap().as_str().parse::<u64>().unwrap_or(0),
                    "faulty": flag == "F",
                    "spare": flag == "S",
                }));
            }
            let state = h.get(2).unwrap().as_str();
            let level = h.get(4).map(|l| l.as_str()).unwrap_or("");
            result.insert(name.clone(), json!({
                "active": state == "active",
                "level": level,
                "members": members,
                "degraded": false,
                "sync": null,
            }));
            current = Some(name);
            continue;
        }
        let Some(cur) = &current else { continue };
        let Some(entry) = result.get_mut(cur) else { continue };
        if let Some(st) = status_re.captures(line) {
            entry["degraded"] = json!(st.get(3).unwrap().as_str().contains('_'));
        }
        if let Some(ac) = action_re.captures(line) {
            let finish = ac.get(3).and_then(|f| f.as_str().parse::<f64>().ok());
            entry["sync"] = json!({
                "action": ac.get(1).unwrap().as_str(),
                "percent": ac.get(2).unwrap().as_str().parse::<f64>().unwrap_or(0.0),
                "finish_min": finish,
            });
        }
    }
    result
}

// --------------------------------------------------------------------------
// ZFS e LVM
// --------------------------------------------------------------------------
const LEAF_TYPES: [&str; 2] = ["disk", "file"];

fn leaf_paths(vdevs: Option<&Value>) -> Vec<String> {
    let mut out = Vec::new();
    let Some(map) = vdevs.and_then(|v| v.as_object()) else { return out };
    for (name, node) in map {
        let kind = node.get("vdev_type").and_then(|v| v.as_str()).unwrap_or("");
        if LEAF_TYPES.contains(&kind) {
            out.push(node.get("path").and_then(|p| p.as_str()).unwrap_or(name).to_string());
        } else {
            out.extend(leaf_paths(node.get("vdevs")));
        }
    }
    out
}

pub fn parse_zpool_status_json(text: Option<&str>) -> HashMap<String, Value> {
    let mut result: HashMap<String, Value> = HashMap::new();
    let Some(text) = text else { return result };
    let Ok(data) = serde_json::from_str::<Value>(text) else { return result };
    let Some(pools) = data.get("pools").and_then(|p| p.as_object()) else { return result };
    for (pool_name, pool) in pools {
        let tops = pool.get("vdevs").and_then(|v| v.as_object());
        let root = tops
            .and_then(|t| t.get(pool_name))
            .or_else(|| tops.and_then(|t| t.values().find(|v| v["vdev_type"] == "root")))
            .cloned()
            .unwrap_or_else(|| json!({}));
        let mut groups: Vec<Value> = Vec::new();
        let mut stripe_members: Vec<String> = Vec::new();
        if let Some(vdevs) = root.get("vdevs").and_then(|v| v.as_object()) {
            for (name, node) in vdevs {
                let kind = node.get("vdev_type").and_then(|v| v.as_str()).unwrap_or("");
                if LEAF_TYPES.contains(&kind) {
                    stripe_members.push(node.get("path").and_then(|p| p.as_str()).unwrap_or(name).to_string());
                } else {
                    groups.push(json!({
                        "name": name, "type": kind,
                        "state": node.get("state"),
                        "members": leaf_paths(node.get("vdevs")),
                    }));
                }
            }
        }
        if !stripe_members.is_empty() {
            groups.push(json!({ "name": "stripe", "type": "stripe", "state": null, "members": stripe_members }));
        }
        let scan = pool.get("scan_stats").cloned().unwrap_or_else(|| json!({}));
        let examined = to_int(scan.get("examined"));
        let total = to_int(scan.get("to_examine"));
        let scanning = scan.get("state").and_then(|s| s.as_str()).unwrap_or("").to_uppercase() == "SCANNING";
        let scan_pct = if scanning && total > 0 {
            Some(((100.0 * examined as f64 / total as f64) * 10.0).round() / 10.0)
        } else {
            None
        };
        result.insert(
            pool_name.clone(),
            json!({
                "state": pool.get("state"),
                "vdevs": groups,
                "scan": scan_pct.map(|p| json!({
                    "action": scan.get("function").and_then(|f| f.as_str()).unwrap_or("").to_lowercase(),
                    "percent": p,
                })),
            }),
        );
    }
    result
}

pub fn parse_zpool_list(text: Option<&str>) -> HashMap<String, Value> {
    let mut result: HashMap<String, Value> = HashMap::new();
    for line in text.unwrap_or("").lines() {
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() >= 5 {
            result.insert(cols[0].to_string(), json!({
                "size": to_int(Some(&json!(cols[1]))),
                "alloc": to_int(Some(&json!(cols[2]))),
                "free": to_int(Some(&json!(cols[3]))),
                "health": cols[4],
            }));
        }
    }
    result
}

pub fn parse_zfs_list(text: Option<&str>) -> HashMap<String, Value> {
    let mut result: HashMap<String, Value> = HashMap::new();
    for line in text.unwrap_or("").lines() {
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() >= 4 {
            result.insert(cols[0].to_string(), json!({
                "used": to_int(Some(&json!(cols[1]))),
                "avail": to_int(Some(&json!(cols[2]))),
                "mountpoint": cols[3],
            }));
        }
    }
    result
}

pub fn collect_zfs() -> Option<Value> {
    if !which("zpool") {
        return None;
    }
    let pools = parse_zpool_list(run(&["zpool", "list", "-Hp", "-o", "name,size,alloc,free,health"], Duration::from_secs(6), false).as_deref());
    if pools.is_empty() {
        return None;
    }
    Some(json!({
        "list": pools,
        "topology": parse_zpool_status_json(run(&["zpool", "status", "-j", "-P"], Duration::from_secs(10), false).as_deref()),
        "datasets": parse_zfs_list(run(&["zfs", "list", "-Hp", "-d", "0", "-o", "name,used,avail,mountpoint"], Duration::from_secs(6), false).as_deref()),
    }))
}

pub fn collect_lvm() -> Option<Value> {
    if !which("pvs") {
        return None;
    }
    let pvs = run(&["pvs", "--noheadings", "--separator", "|", "--units", "b", "--nosuffix", "-o", "pv_name,vg_name"], Duration::from_secs(6), false)?;
    let vgs = run(&["vgs", "--noheadings", "--separator", "|", "--units", "b", "--nosuffix", "-o", "vg_name,vg_size,vg_free"], Duration::from_secs(6), false)?;
    if pvs.trim().is_empty() || vgs.trim().is_empty() {
        return None;
    }
    let mut pv_map: HashMap<String, Vec<String>> = HashMap::new();
    for line in pvs.lines() {
        let cols: Vec<&str> = line.split('|').map(|c| c.trim()).collect();
        if cols.len() >= 2 && !cols[1].is_empty() {
            pv_map.entry(cols[1].to_string()).or_default().push(cols[0].to_string());
        }
    }
    let mut groups = json!({});
    for line in vgs.lines() {
        let cols: Vec<&str> = line.split('|').map(|c| c.trim()).collect();
        if cols.len() >= 3 {
            groups[cols[0]] = json!({
                "size": to_int(Some(&json!(cols[1].split('.').next().unwrap_or("0")))),
                "free": to_int(Some(&json!(cols[2].split('.').next().unwrap_or("0")))),
                "pvs": pv_map.get(cols[0]).cloned().unwrap_or_default(),
            });
        }
    }
    Some(groups)
}

fn which(bin: &str) -> bool {
    std::env::var("PATH").unwrap_or_default().split(':').any(|d| Path::new(d).join(bin).exists())
}

// --------------------------------------------------------------------------
// Temperatura e SMART
// --------------------------------------------------------------------------
pub fn hwmon_temperature(kname: &str) -> Option<f64> {
    let base = Path::new("/sys/block").join(kname).join("device");
    for sub in ["hwmon", "hwmon/hwmon"] {
        let dir = base.join(sub);
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for e in entries.filter_map(|e| e.ok()) {
            let f = e.path().join("temp1_input");
            if let Ok(v) = std::fs::read_to_string(&f) {
                if let Ok(millic) = v.trim().parse::<i64>() {
                    return Some(((millic as f64 / 1000.0) * 10.0).round() / 10.0);
                }
            }
        }
    }
    None
}

pub fn parse_smart(text: Option<&str>) -> Option<Value> {
    let info: Value = serde_json::from_str(text?).ok()?;
    let status = info.get("smart_status").cloned().unwrap_or_else(|| json!({}));
    let mut temp = info.get("temperature").and_then(|t| t.get("current")).cloned();
    let hours = info.get("power_on_time").and_then(|p| p.get("hours")).cloned();
    if temp.is_none() {
        temp = info.get("nvme_smart_health_information_log").and_then(|n| n.get("temperature")).cloned();
    }
    let health = if status.get("passed").is_none() {
        Value::Null
    } else if status["passed"] == json!(true) {
        json!("ok")
    } else {
        json!("fail")
    };
    Some(json!({ "health": health, "temp": temp, "hours": hours }))
}

/// Cache de SMART em thread dedicada (600 s), como `SmartCache`.
pub struct SmartCache {
    pub data: Mutex<HashMap<String, Value>>,
    disks: Mutex<Vec<String>>,
}

impl SmartCache {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { data: Mutex::new(HashMap::new()), disks: Mutex::new(Vec::new()) })
    }

    pub fn set_disks(&self, knames: Vec<String>) {
        let mut d = self.disks.lock().unwrap();
        if *d != knames {
            *d = knames;
        }
    }

    pub fn start(self: &Arc<Self>) {
        let this = self.clone();
        std::thread::Builder::new().name("smart".into()).spawn(move || loop {
            for kname in this.disks.lock().unwrap().clone() {
                let out = run(
                    &["smartctl", "-j", "-H", "-A", "-n", "standby", &format!("/dev/{kname}")],
                    Duration::from_secs(20), true,
                );
                if let Some(parsed) = parse_smart(out.as_deref()) {
                    this.data.lock().unwrap().insert(kname, parsed);
                }
            }
            std::thread::sleep(Duration::from_secs(600));
        }).ok();
    }
}

// --------------------------------------------------------------------------
// Montagem do inventário
// --------------------------------------------------------------------------
pub fn pool_state(health: Option<&str>, degraded: bool, syncing: bool) -> &'static str {
    let h = health.unwrap_or("").to_uppercase();
    if matches!(h.as_str(), "FAULTED" | "UNAVAIL" | "REMOVED") {
        return "faulty";
    }
    if h == "OFFLINE" {
        return "offline";
    }
    if h == "DEGRADED" || degraded {
        return "degraded";
    }
    if syncing {
        return "syncing";
    }
    if h.is_empty() || h == "ONLINE" {
        return "online";
    }
    "unknown"
}

fn zfs_level(vdevs: &[Value]) -> String {
    let kinds: Vec<&str> = vdevs.iter().map(|v| v["type"].as_str().unwrap_or("?")).collect();
    if kinds.is_empty() {
        return "?".to_string();
    }
    let uniq: BTreeSet<&str> = kinds.iter().copied().collect();
    if uniq == BTreeSet::from(["stripe"]) {
        return "Stripe".to_string();
    }
    if uniq.len() == 1 {
        let label = kinds[0];
        return if kinds.len() == 1 { label.to_string() } else { format!("{label} ×{}", kinds.len()) };
    }
    "misto".to_string()
}

pub fn build_inventory(
    devs: &[Value],
    md: Option<&HashMap<String, Value>>,
    zfs: Option<&Value>,
    lvm: Option<&Value>,
    usage: &dyn Fn(&str) -> Option<Value>,
    extras: &dyn Fn(&str) -> Map<String, Value>,
    resolve: &dyn Fn(&str) -> String,
) -> Value {
    let (nodes, parents, children) = flatten(devs);
    let default_md: HashMap<String, Value> = HashMap::new();
    let md = md.unwrap_or(&default_md);
    let skip_disk = Regex::new(r"^(zram|ram|loop|nbd|zd|dm-|sr|fd)\d*").unwrap();
    let roles_by_fstype: HashMap<&str, &str> = HashMap::from([
        ("linux_raid_member", "raid"), ("zfs_member", "zfs"),
        ("LVM2_member", "lvm"), ("crypto_LUKS", "luks"),
    ]);

    // ---- discos físicos ---------------------------------------------------
    let mut disks: BTreeMap<String, Value> = BTreeMap::new();
    for (key, node) in &nodes {
        if node.get("type").and_then(|t| t.as_str()) != Some("disk") || skip_disk.is_match(key) {
            continue;
        }
        let (kind, label, iface) = classify(node);
        let mut entries: Vec<Value> = Vec::new();
        let mut sources: Vec<String> = vec![key.clone()];
        if let Some(kids) = children.get(key) {
            for c in kids {
                if nodes.get(c).and_then(|n| n.get("type")).and_then(|t| t.as_str()) == Some("part") {
                    sources.push(c.clone());
                }
            }
        }
        for src in &sources {
            let n = &nodes[src];
            let fstype = n.get("fstype").and_then(|f| f.as_str());
            let mps = n.get("mountpoints").and_then(|m| m.as_array()).map(|a| !a.is_empty()).unwrap_or(false);
            if fstype.map(|f| f.is_empty()).unwrap_or(true) && !mps && src == key {
                continue;
            }
            let role = roles_by_fstype.get(fstype.unwrap_or("")).copied();
            let mut mounts: Vec<Value> = Vec::new();
            if !matches!(role, Some("raid") | Some("zfs")) {
                let mut all = vec![src.clone()];
                all.extend(descendants(src, &children));
                mounts = mount_usages(&all, &nodes, usage);
            }
            entries.push(json!({
                "name": src,
                "size": if src != key { n.get("size").cloned().unwrap_or(Value::Null) } else { Value::Null },
                "fstype": n.get("fstype"),
                "label": n.get("label"),
                "role": role,
                "mounts": mounts,
            }));
        }
        let mut used: u64 = 0;
        let mut total: u64 = 0;
        for e in &entries {
            for m in e["mounts"].as_array().unwrap_or(&vec![]) {
                used += m["used"].as_u64().unwrap_or(0);
                total += m["total"].as_u64().unwrap_or(0);
            }
        }
        let model_parts: Vec<&str> = [node.get("vendor"), node.get("model")]
            .iter()
            .filter_map(|v| v.and_then(|v| v.as_str()).map(|s| s.trim()))
            .filter(|s| !s.is_empty())
            .collect();
        let mut disk = json!({
            "id": key,
            "path": node.get("path").and_then(|p| p.as_str()).unwrap_or(&format!("/dev/{key}")),
            "kind": kind, "kind_label": label, "iface": iface,
            "model": if model_parts.is_empty() { Value::Null } else { json!(model_parts.join(" ")) },
            "serial": node.get("serial"),
            "size": node.get("size").cloned().unwrap_or(json!(0)),
            "removable": to_bool(node.get("hotplug")),
            "readonly": to_bool(node.get("ro")),
            "partitions": entries,
            "fs_used": if total > 0 { json!(used) } else { Value::Null },
            "fs_total": if total > 0 { json!(total) } else { Value::Null },
            "pools": [],
        });
        if let Some(obj) = disk.as_object_mut() {
            for (k, v) in extras(key) {
                obj.insert(k, v);
            }
        }
        disks.insert(key.clone(), disk);
    }

    let mut pools: Vec<Value> = Vec::new();

    let attach = |disks: &mut BTreeMap<String, Value>,
                  pool_id: &str,
                  members: &BTreeSet<String>,
                  roles: &HashMap<String, String>,
                  vdev: &HashMap<String, String>|
     -> Vec<String> {
        let ids: Vec<String> = members
            .iter()
            .filter(|m| disks.contains_key(*m))
            .cloned()
            .collect();
        for d in &ids {
            if let Some(disk) = disks.get_mut(d) {
                disk["pools"].as_array_mut().unwrap().push(json!({
                    "id": pool_id,
                    "role": roles.get(d).cloned().unwrap_or_else(|| "active".into()),
                    "vdev": vdev.get(d).cloned().map(Value::String).unwrap_or(Value::Null),
                }));
            }
        }
        ids
    };

    // ---- mdadm ------------------------------------------------------------
    for (key, node) in &nodes {
        let kind = node.get("type").and_then(|t| t.as_str()).unwrap_or("");
        if !(kind.starts_with("raid") || matches!(kind, "linear" | "md")) {
            continue;
        }
        let info = md.get(key).cloned().unwrap_or_else(|| json!({}));
        let mut members = disk_ancestors(key, &nodes, &parents);
        let mut roles: HashMap<String, String> = HashMap::new();
        if let Some(mem) = info["members"].as_array() {
            for m in mem {
                let name = m["name"].as_str().unwrap_or("");
                if nodes.contains_key(name) {
                    for d in disk_ancestors(name, &nodes, &parents) {
                        roles.insert(d.clone(), if m["faulty"] == json!(true) {
                            "faulty".to_string()
                        } else if m["spare"] == json!(true) {
                            "spare".to_string()
                        } else {
                            "active".to_string()
                        });
                        members.insert(d);
                    }
                }
            }
        }
        let mut all = vec![key.clone()];
        all.extend(descendants(key, &children));
        let mounts = mount_usages(&all, &nodes, usage);
        let sync = info["sync"].clone();
        let pool_id = format!("md:{key}");
        let ids = attach(&mut disks, &pool_id, &members, &roles, &HashMap::new());
        let degraded = info["degraded"] == json!(true) || roles.values().any(|r| r == "faulty");
        let level = {
            let l = info["level"].as_str().unwrap_or(kind);
            if l.is_empty() { "RAID".to_string() } else { l.to_uppercase() }
        };
        pools.push(json!({
            "id": pool_id, "type": "mdadm", "type_label": "RAID por software (mdadm)",
            "name": key, "level": level,
            "state": pool_state(None, degraded, !sync.is_null()),
            "sync": sync,
            "size": node.get("size").cloned().unwrap_or(json!(0)),
            "used": mounts.first().map(|m| m["used"].clone()).unwrap_or(Value::Null),
            "total": mounts.first().map(|m| m["total"].clone()).unwrap_or(Value::Null),
            "mountpoint": mounts.first().map(|m| m["path"].clone()).unwrap_or(Value::Null),
            "members": ids, "vdevs": [], "datasets": [],
        }));
    }

    // ---- ZFS --------------------------------------------------------------
    if let Some(zfs) = zfs {
        if let Some(list) = zfs["list"].as_object() {
            for (name, summary) in list {
                let topo = &zfs["topology"][name];
                let mut vdev_of: HashMap<String, String> = HashMap::new();
                let mut members: BTreeSet<String> = BTreeSet::new();
                let mut vdevs_out: Vec<Value> = Vec::new();
                if let Some(groups) = topo["vdevs"].as_array() {
                    for group in groups {
                        let mut group_disks: Vec<String> = Vec::new();
                        for path in group["members"].as_array().unwrap_or(&vec![]).iter()
                            .filter_map(|p| p.as_str())
                        {
                            let kname = PathBuf::from(resolve(path))
                                .file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
                            for d in disk_ancestors(&kname, &nodes, &parents) {
                                vdev_of.insert(d.clone(), group["name"].as_str().unwrap_or("").to_string());
                                group_disks.push(d.clone());
                                members.insert(d);
                            }
                        }
                        let mut uniq: Vec<String> = group_disks;
                        uniq.sort_by_cached_key(|k| natural_key(k));
                        uniq.dedup();
                        vdevs_out.push(json!({
                            "name": group["name"], "type": group["type"], "state": group["state"],
                            "disks": uniq,
                        }));
                    }
                }
                if topo.is_null() {
                    for (key, node) in &nodes {
                        if node.get("fstype").and_then(|f| f.as_str()) == Some("zfs_member")
                            && node.get("label").and_then(|l| l.as_str()) == Some(name)
                        {
                            members.extend(disk_ancestors(key, &nodes, &parents));
                        }
                    }
                }
                let root = &zfs["datasets"][name];
                let used = if !root.is_null() { root["used"].clone() } else { summary["alloc"].clone() };
                let total = if !root.is_null() {
                    json!(root["used"].as_u64().unwrap_or(0) + root["avail"].as_u64().unwrap_or(0))
                } else {
                    summary["size"].clone()
                };
                let scan = topo["scan"].clone();
                let pool_id = format!("zfs:{name}");
                let ids = attach(&mut disks, &pool_id, &members, &HashMap::new(), &vdev_of);
                let mp = root["mountpoint"].as_str().unwrap_or("");
                pools.push(json!({
                    "id": pool_id, "type": "zfs", "type_label": "Pool ZFS",
                    "name": name,
                    "level": if !topo.is_null() { zfs_level(topo["vdevs"].as_array().unwrap_or(&vec![])) } else { "ZFS".to_string() },
                    "state": pool_state(summary["health"].as_str(), false, !scan.is_null()),
                    "sync": scan,
                    "size": summary["size"].clone(), "used": used, "total": total,
                    "mountpoint": if mp.starts_with('/') { json!(mp) } else { Value::Null },
                    "members": ids, "vdevs": vdevs_out, "datasets": [],
                }));
            }
        }
    }

    // ---- Btrfs com vários dispositivos ------------------------------------
    let mut by_uuid: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (key, node) in &nodes {
        if node.get("fstype").and_then(|f| f.as_str()) == Some("btrfs") {
            if let Some(uuid) = node.get("uuid").and_then(|u| u.as_str()) {
                if !uuid.is_empty() {
                    by_uuid.entry(uuid.to_string()).or_default().push(key.clone());
                }
            }
        }
    }
    for (uuid, keys) in &by_uuid {
        if keys.len() < 2 {
            continue;
        }
        let mut members: BTreeSet<String> = BTreeSet::new();
        for k in keys {
            members.extend(disk_ancestors(k, &nodes, &parents));
        }
        let mounts = mount_usages(keys, &nodes, usage);
        let pool_id = format!("btrfs:{}", &uuid[..8.min(uuid.len())]);
        let ids = attach(&mut disks, &pool_id, &members, &HashMap::new(), &HashMap::new());
        let label = nodes[keys[0].as_str()].get("label").and_then(|l| l.as_str())
            .filter(|l| !l.is_empty()).map(|l| l.to_string())
            .unwrap_or_else(|| uuid[..8.min(uuid.len())].to_string());
        pools.push(json!({
            "id": pool_id, "type": "btrfs", "type_label": "Btrfs com vários discos",
            "name": label, "level": "Btrfs",
            "state": "online", "sync": null,
            "size": json!(keys.iter().filter_map(|k| nodes[k].get("size").and_then(|s| s.as_u64())).sum::<u64>()),
            "used": mounts.first().map(|m| m["used"].clone()).unwrap_or(Value::Null),
            "total": mounts.first().map(|m| m["total"].clone()).unwrap_or(Value::Null),
            "mountpoint": mounts.first().map(|m| m["path"].clone()).unwrap_or(Value::Null),
            "members": ids, "vdevs": [], "datasets": [],
        }));
    }

    // ---- LVM (só grupos que atravessam mais de um disco) -------------------
    if let Some(lvm) = lvm {
        if let Some(groups) = lvm.as_object() {
            for (vg, info) in groups {
                let mut members: BTreeSet<String> = BTreeSet::new();
                for pv in info["pvs"].as_array().unwrap_or(&vec![]).iter().filter_map(|p| p.as_str()) {
                    let base = PathBuf::from(resolve(pv))
                        .file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
                    members.extend(disk_ancestors(&base, &nodes, &parents));
                }
                if members.len() < 2 {
                    continue;
                }
                let pool_id = format!("lvm:{vg}");
                let ids = attach(&mut disks, &pool_id, &members, &HashMap::new(), &HashMap::new());
                let size = info["size"].as_u64().unwrap_or(0);
                pools.push(json!({
                    "id": pool_id, "type": "lvm", "type_label": "Grupo de volumes LVM",
                    "name": vg, "level": "LVM",
                    "state": "online", "sync": null,
                    "size": json!(size), "used": json!(size - info["free"].as_u64().unwrap_or(0)),
                    "total": json!(size),
                    "mountpoint": null,
                    "members": ids, "vdevs": [], "datasets": [],
                }));
            }
        }
    }

    pools.sort_by(|a, b| {
        let ka = natural_key(a["name"].as_str().unwrap_or(""));
        let kb = natural_key(b["name"].as_str().unwrap_or(""));
        ka.cmp(&kb)
    });
    let ordered: Vec<Value> = disks.into_values().collect();
    json!({ "disks": ordered, "pools": pools, "ts": now_secs() })
}

fn now_secs() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs_f64()
}

// --------------------------------------------------------------------------
// Serviço com cache curto
// --------------------------------------------------------------------------
pub struct InventoryService {
    ttl: Duration,
    cache: Mutex<Option<(Value, Instant)>>,
    pub smart: Arc<SmartCache>,
}

impl InventoryService {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            ttl: Duration::from_secs(3),
            cache: Mutex::new(None),
            smart: SmartCache::new(),
        })
    }

    fn extras(&self, kname: &str) -> Map<String, Value> {
        let smart = self.smart.data.lock().unwrap().get(kname).cloned().unwrap_or_else(|| json!({}));
        let temp = hwmon_temperature(kname).map(Value::from).unwrap_or_else(|| smart["temp"].clone());
        let mut m = Map::new();
        m.insert("temp".into(), temp);
        m.insert("health".into(), smart["health"].clone());
        m.insert("power_on_hours".into(), smart["hours"].clone());
        m
    }

    pub fn get(&self) -> Value {
        {
            let cache = self.cache.lock().unwrap();
            if let Some((inv, stamp)) = cache.as_ref() {
                if stamp.elapsed() < self.ttl {
                    return inv.clone();
                }
            }
        }
        if let Ok(fixture) = std::env::var("PANEL_MOCK_DISKS") {
            if let Ok(data) = std::fs::read_to_string(&fixture).map_err(|_| ()).and_then(|t| serde_json::from_str::<Value>(&t).map_err(|_| ())) {
                let md = parse_mdstat(data.get("mdstat").and_then(|m| m.as_str()));
                let zfs = data.get("zpool_list").filter(|z| !z.is_null()).map(|_| {
                    json!({
                        "list": parse_zpool_list(data["zpool_list"].as_str()),
                        "topology": parse_zpool_status_json(data["zpool_status"].as_str()),
                        "datasets": parse_zfs_list(data["zfs_list"].as_str()),
                    })
                });
                let devs: Vec<Value> = data["lsblk"].as_array().cloned().unwrap_or_default();
                let mut inv = build_inventory(
                    &devs, Some(&md), zfs.as_ref(), None,
                    &|_path| Some(json!({ "path": _path, "used": 120_000_000_000u64, "total": 400_000_000_000u64 })),
                    &|_k| Map::new(),
                    &|p| p.to_string(),
                );
                for d in inv["disks"].as_array_mut().unwrap() {
                    d["temp"] = json!(if d["kind"] == "hdd" { 41.0 } else { 38.0 });
                    d["health"] = json!("ok");
                }
                *self.cache.lock().unwrap() = Some((inv.clone(), Instant::now()));
                return inv;
            }
        }
        let raw = match run(&["lsblk", "-J", "-b", "-o", LSBLK_COLUMNS], Duration::from_secs(6), false) {
            Some(r) => r,
            None => {
                return json!({ "disks": [], "pools": [], "ts": now_secs(), "error": "Não foi possível executar o lsblk." })
            }
        };
        let devs: Vec<Value> = match serde_json::from_str::<Value>(&raw) {
            Ok(v) => v["blockdevices"].as_array().cloned().unwrap_or_default(),
            Err(_) => return json!({ "disks": [], "pools": [], "ts": now_secs(), "error": "Resposta inválida do lsblk." }),
        };
        let mdstat = std::fs::read_to_string("/proc/mdstat").ok();
        let md = parse_mdstat(mdstat.as_deref());
        let inv = build_inventory(&devs, Some(&md), collect_zfs().as_ref(), collect_lvm().as_ref(),
            &|p| fs_usage(p), &|k| self.extras(k), &realpath);
        let ids: Vec<String> = inv["disks"].as_array().map(|d| {
            d.iter().filter_map(|x| x["id"].as_str().map(|s| s.to_string())).collect()
        }).unwrap_or_default();
        self.smart.set_disks(ids);
        if which("smartctl") && !self.smart_started() {
            self.smart.start();
            self.mark_smart_started();
        }
        *self.cache.lock().unwrap() = Some((inv.clone(), Instant::now()));
        inv
    }
}

fn realpath(p: &str) -> String {
    std::fs::canonicalize(p).map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| p.to_string())
}

fn smart_started_flag() -> &'static Mutex<bool> {
    static F: OnceLock<Mutex<bool>> = OnceLock::new();
    F.get_or_init(|| Mutex::new(false))
}

impl InventoryService {
    fn smart_started(&self) -> bool {
        *smart_started_flag().lock().unwrap()
    }
    fn mark_smart_started(&self) {
        *smart_started_flag().lock().unwrap() = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lsblk_fixture() -> Vec<Value> {
        serde_json::from_str(
            r#"[
            {"name":"sda","kname":"sda","path":"/dev/sda","type":"disk","size":"500107862016",
             "rota":"1","tran":"sata","model":"WDC WD5000AZLX","vendor":"ATA","serial":"WD-123",
             "fstype":null,"mountpoints":null,"label":null,"uuid":null,"ro":"0","hotplug":"0",
             "children":[
                {"name":"sda1","kname":"sda1","type":"part","size":"107374182400","fstype":"ext4",
                 "mountpoints":["/"],"label":"raiz","uuid":"abc-1","ro":"0"},
                {"name":"sda2","kname":"sda2","type":"part","size":"392736792576","fstype":"linux_raid_member",
                 "mountpoints":null,"label":null,"uuid":null,"ro":"0"}
             ]},
            {"name":"sdb","kname":"sdb","path":"/dev/sdb","type":"disk","size":"500107862016",
             "rota":"1","tran":"sata","model":"WDC WD5000AZLX","vendor":"ATA","serial":"WD-456",
             "fstype":null,"mountpoints":null,"ro":"0","hotplug":"0","children":[
                {"name":"sdb1","kname":"sdb1","type":"part","size":"392736792576","fstype":"linux_raid_member",
                 "mountpoints":null,"ro":"0"}
             ]},
            {"name":"md0","kname":"md0","type":"raid1","size":"392736743424","fstype":"ext4",
             "mountpoints":["/dados"],"label":"raid","uuid":"md-uuid","ro":"0"},
            {"name":"zram0","kname":"zram0","type":"disk","size":"2000000000","fstype":null,"mountpoints":null,"ro":"0"}
        ]"#,
        ).unwrap()
    }

    fn mdstat_fixture() -> &'static str {
        "md0 : active raid1 sdb1[1] sda2[0]\n      392736743424 blocks super 1.2 [2/2] [UU]\n"
    }

    #[test]
    fn natural_order_like_python() {
        let mut v = vec!["sda10", "sda2", "sdb", "sda1"];
        v.sort_by_cached_key(|k| natural_key(k));
        assert_eq!(v, vec!["sda1", "sda2", "sda10", "sdb"]);
    }

    #[test]
    fn parses_mdstat_members_degraded_and_sync() {
        let md = parse_mdstat(Some("md0 : active raid1 sdb1[1] sda2[0](F)\n      123 blocks [2/1] [U_]\n      [=====>...........]  recovery = 42.5% (123/456) finish=3.2min\n"));
        let e = &md["md0"];
        assert_eq!(e["active"], json!(true));
        assert_eq!(e["level"], json!("raid1"));
        assert_eq!(e["members"][0]["name"], json!("sdb1"));
        assert_eq!(e["members"][1]["faulty"], json!(true));
        assert_eq!(e["degraded"], json!(true));
        assert_eq!(e["sync"]["percent"], json!(42.5));
        assert_eq!(e["sync"]["finish_min"], json!(3.2));
        // Sem sync
        let md2 = parse_mdstat(Some(mdstat_fixture()));
        assert!(md2["md0"]["sync"].is_null());
    }

    #[test]
    fn classifies_disk_kinds() {
        let (nodes, _, _) = flatten(&lsblk_fixture());
        let (kind, label, iface) = classify(&nodes["sda"]);
        assert_eq!((kind.as_str(), label.as_str(), iface.as_str()), ("hdd", "HDD SATA", "SATA"));
        let nv = json!({"kname": "nvme0n1", "tran": "nvme", "rota": false});
        assert_eq!(classify(nv.as_object().unwrap()).0, "nvme");
        let usb = json!({"kname": "sdc", "tran": "usb", "rota": true});
        assert_eq!(classify(usb.as_object().unwrap()).1, "USB HDD");
        let virt = json!({"kname": "vda", "tran": "", "rota": true});
        assert_eq!(classify(virt.as_object().unwrap()).0, "virtual");
    }

    #[test]
    fn build_inventory_md_pool_with_members() {
        let md = parse_mdstat(Some(mdstat_fixture()));
        let inv = build_inventory(
            &lsblk_fixture(), Some(&md), None, None,
            &|p| Some(json!({ "path": p, "used": 100u64, "total": 200u64 })),
            &|_k| Map::new(),
            &|p| p.to_string(),
        );
        let ids: Vec<&str> = inv["disks"].as_array().unwrap().iter().map(|d| d["id"].as_str().unwrap()).collect();
        // zram0 pulado; md0 é pool (type raid1), não entra como disco
        assert_eq!(ids, vec!["sda", "sdb"]);
        let pool = &inv["pools"][0];
        assert_eq!(pool["id"], json!("md:md0"));
        assert_eq!(pool["type"], json!("mdadm"));
        assert_eq!(pool["members"], json!(["sda", "sdb"]));
        assert_eq!(pool["state"], json!("online"));
        assert_eq!(pool["mountpoint"], json!("/dados"));
        // sda2/sdb1 participam como raid; sda1 tem montagem /
        let sda = inv["disks"].as_array().unwrap().iter().find(|d| d["id"] == "sda").unwrap();
        let roles: Vec<&str> = sda["pools"].as_array().unwrap().iter().map(|p| p["role"].as_str().unwrap()).collect();
        assert_eq!(roles, vec!["active"]);
        let part1 = sda["partitions"].as_array().unwrap().iter().find(|p| p["name"] == "sda1").unwrap();
        assert_eq!(part1["mounts"][0]["path"], json!("/"));
        assert_eq!(part1["mounts"][0]["total"], json!(200));
        // sda2 é linux_raid_member: role raid → sem montagens no cálculo
        let part2 = sda["partitions"].as_array().unwrap().iter().find(|p| p["name"] == "sda2").unwrap();
        assert_eq!(part2["role"], json!("raid"));
        assert_eq!(part2["mounts"], json!([]));
        assert_eq!(sda["fs_total"], json!(200));
    }

    #[test]
    fn zfs_pool_from_topology() {
        // Formato PARSEADO de parse_zpool_status_json (como no Python).
        let zfs = json!({
            "list": {"tank": {"size": 100u64, "alloc": 40u64, "free": 60u64, "health": "ONLINE"}},
            "topology": {"tank": {"state": "ONLINE", "scan": null, "vdevs": [
                {"name": "mirror-0", "type": "mirror", "state": "ONLINE",
                 "members": ["/dev/sda2", "/dev/sdb1"]}
            ]}},
            "datasets": {"tank": {"used": 30u64, "avail": 70u64, "mountpoint": "/tank"}}});
        let inv = build_inventory(
            &lsblk_fixture(), None, Some(&zfs), None,
            &|p| Some(json!({ "path": p, "used": 1u64, "total": 2u64 })),
            &|_k| Map::new(),
            &|p| p.to_string(),
        );
        let pool = inv["pools"].as_array().unwrap().iter().find(|p| p["type"] == "zfs").unwrap();
        assert_eq!(pool["id"], json!("zfs:tank"));
        assert_eq!(pool["level"], json!("mirror")); // grupo único: rótulo sem contador
        assert_eq!(pool["state"], json!("online"));
        assert_eq!(pool["members"], json!(["sda", "sdb"]));
        assert_eq!(pool["used"], json!(30));
        assert_eq!(pool["total"], json!(100));
        assert_eq!(pool["mountpoint"], json!("/tank"));
        assert_eq!(pool["vdevs"][0]["name"], json!("mirror-0"));
        assert_eq!(pool["vdevs"][0]["disks"], json!(["sda", "sdb"]));
    }

    #[test]
    fn btrfs_multi_disk_pool() {
        let mut devs = lsblk_fixture();
        devs.push(json!({"name":"sdc","kname":"sdc","path":"/dev/sdc","type":"disk","size":"100",
            "rota":"0","fstype":null,"mountpoints":null,"ro":"0","children":[
            {"name":"sdc1","kname":"sdc1","type":"part","size":"90","fstype":"btrfs",
             "mountpoints":["/btrfs"],"label":"pool-b","uuid":"btrfs-uuid-1234","ro":"0"}]}));
        devs[0]["children"].as_array_mut().unwrap().push(json!(
            {"name":"sda3","kname":"sda3","type":"part","size":"7000","fstype":"btrfs",
             "mountpoints":["/btrfs"],"label":"pool-b","uuid":"btrfs-uuid-1234","ro":"0"}));
        let inv = build_inventory(
            &devs, None, None, None,
            &|p| Some(json!({ "path": p, "used": 10u64, "total": 20u64 })),
            &|_k| Map::new(),
            &|p| p.to_string(),
        );
        let pool = inv["pools"].as_array().unwrap().iter().find(|p| p["type"] == "btrfs").unwrap();
        assert_eq!(pool["id"], json!("btrfs:btrfs-uu"));
        assert_eq!(pool["members"], json!(["sda", "sdc"]));
        assert_eq!(pool["name"], json!("pool-b"));
    }

    #[test]
    fn smart_parse_fields() {
        let s = parse_smart(Some(r#"{"smart_status":{"passed":true},"temperature":{"current":38},"power_on_time":{"hours":1234}}"#)).unwrap();
        assert_eq!(s["health"], json!("ok"));
        assert_eq!(s["temp"], json!(38));
        assert_eq!(s["hours"], json!(1234));
        let nvme = parse_smart(Some(r#"{"nvme_smart_health_information_log":{"temperature":41}}"#)).unwrap();
        assert_eq!(nvme["temp"], json!(41));
        assert!(parse_smart(Some("lixo")).is_none());
        assert!(parse_smart(None).is_none());
    }

    #[test]
    fn inventory_service_with_fixture() {
        let dir = std::env::temp_dir().join(format!("cobalt-disks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fixture = dir.join("mock.json");
        std::fs::write(&fixture, json!({
            "lsblk": lsblk_fixture(),
            "mdstat": mdstat_fixture(),
            "zpool_list": null,
        }).to_string()).unwrap();
        std::env::set_var("PANEL_MOCK_DISKS", &fixture);
        let svc = InventoryService::new();
        let inv = svc.get();
        assert_eq!(inv["disks"].as_array().unwrap().len(), 2);
        assert_eq!(inv["disks"][0]["temp"], json!(41.0)); // sda é HDD
        assert_eq!(inv["disks"][1]["temp"], json!(41.0)); // sdb também
        assert_eq!(inv["disks"][0]["health"], json!("ok"));
        std::env::remove_var("PANEL_MOCK_DISKS");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
