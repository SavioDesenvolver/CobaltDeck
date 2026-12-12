//! Coleta local real via sysinfo; nenhum comando shell é executado.

use std::time::Instant;

use sysinfo::{Disks, Networks, System};

use crate::agent_protocol::{
    AgentSnapshot, AgentSystemInfo, DiskMetric, NodeMetrics, AGENT_PROTOCOL_VERSION,
};

pub struct Collector {
    system: System,
    networks: Networks,
    disks: Disks,
    last_net: Option<(u64, u64, Instant)>,
}

impl Collector {
    pub fn new() -> Self {
        Self {
            system: System::new_all(),
            networks: Networks::new_with_refreshed_list(),
            disks: Disks::new_with_refreshed_list(),
            last_net: None,
        }
    }

    pub fn snapshot(&mut self, node_id: &str) -> AgentSnapshot {
        self.system.refresh_cpu_usage();
        self.system.refresh_memory();
        self.networks.refresh(true);
        self.disks.refresh(true);

        let cpus = self.system.cpus();
        let cpu_pct = cpus
            .first()
            .map(|cpu| cpu.cpu_usage() as f64)
            .unwrap_or_else(|| {
                if cpus.is_empty() {
                    0.0
                } else {
                    cpus.iter().map(|cpu| cpu.cpu_usage() as f64).sum::<f64>() / cpus.len() as f64
                }
            });
        let cpu_model = cpus
            .first()
            .map(|cpu| cpu.brand().trim().to_string())
            .unwrap_or_default();
        let ram_used = self.system.used_memory().min(self.system.total_memory());
        let swap_used = self.system.used_swap().min(self.system.total_swap());
        let load = System::load_average();

        let mut transmitted = 0u64;
        let mut received = 0u64;
        for (name, data) in &self.networks {
            if name != "lo" {
                transmitted = transmitted.saturating_add(data.total_transmitted());
                received = received.saturating_add(data.total_received());
            }
        }
        let now = Instant::now();
        let (net_up_bps, net_down_bps) = match self.last_net.replace((transmitted, received, now)) {
            Some((old_sent, old_received, old_at)) => {
                let span = old_at.elapsed().as_secs_f64().max(0.001);
                (
                    (transmitted.saturating_sub(old_sent) as f64 / span)
                        .round()
                        .max(0.0) as u64,
                    (received.saturating_sub(old_received) as f64 / span)
                        .round()
                        .max(0.0) as u64,
                )
            }
            None => (0, 0),
        };
        let disks = self
            .disks
            .list()
            .iter()
            .map(|disk| {
                let total = disk.total_space();
                let available = disk.available_space().min(total);
                DiskMetric {
                    name: disk.name().to_string_lossy().chars().take(128).collect(),
                    mount_point: disk
                        .mount_point()
                        .to_string_lossy()
                        .chars()
                        .take(512)
                        .collect(),
                    fs_type: disk
                        .file_system()
                        .to_string_lossy()
                        .chars()
                        .take(64)
                        .collect(),
                    total_bytes: total,
                    used_bytes: total.saturating_sub(available),
                    available_bytes: available,
                    removable: disk.is_removable(),
                }
            })
            .take(crate::agent_protocol::MAX_DISKS)
            .collect();

        AgentSnapshot {
            protocol_version: AGENT_PROTOCOL_VERSION,
            node_id: node_id.into(),
            agent_version: env!("CARGO_PKG_VERSION").into(),
            sent_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_secs() as i64)
                .unwrap_or(0),
            capabilities: vec![
                "monitor".into(),
                "hardware".into(),
                "storage".into(),
                "network".into(),
            ],
            system: AgentSystemInfo {
                hostname: System::host_name().unwrap_or_default(),
                os_name: System::long_os_version()
                    .or_else(System::name)
                    .unwrap_or_default(),
                os_version: System::os_version().unwrap_or_default(),
                kernel: System::kernel_version().unwrap_or_default(),
                arch: std::env::consts::ARCH.into(),
                cpu_model,
                cpu_cores: System::physical_core_count().unwrap_or(cpus.len().max(1)) as u32,
                cpu_threads: cpus.len().max(1) as u32,
                boot_time: System::boot_time(),
            },
            metrics: NodeMetrics {
                cpu_pct: cpu_pct.clamp(0.0, 100.0),
                ram_used,
                ram_total: self.system.total_memory(),
                swap_used,
                swap_total: self.system.total_swap(),
                load: [load.one.max(0.0), load.five.max(0.0), load.fifteen.max(0.0)],
                uptime_secs: System::uptime(),
                net_up_bps,
                net_down_bps,
                disks,
            },
            workloads: Default::default(),
            operation_results: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coleta_real_respeita_o_contrato() {
        let mut collector = Collector::new();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let snapshot = collector.snapshot("nd_teste_local");
        assert!(snapshot.validate(snapshot.sent_at).is_ok());
        assert!(snapshot.metrics.ram_total > 0);
        assert!(!snapshot.system.hostname.is_empty());
        assert!(snapshot.system.cpu_threads >= 1);
    }
}
