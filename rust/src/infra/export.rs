//! Exportação JSON, CSV e Prometheus.
//!
//! Funções puras, sem acesso a rede, para permitir testes determinísticos. O
//! store decide quais Nodes/dados entram; segredos nunca fazem parte do
//! conjunto exportado.

use serde_json::Value;

use super::protocol::MetricPoint;

pub fn metrics_csv(points: &[(String, String, MetricPoint)]) -> String {
    let mut out = String::from(
        "node_id,node_name,received_at,sent_at,cpu_pct,ram_used_bytes,ram_total_bytes,swap_used_bytes,swap_total_bytes,load1,load5,load15,uptime_secs,net_up_bps,net_down_bps,storage_total_bytes,storage_used_bytes\n",
    );
    for (id, name, point) in points {
        let total: u64 = point
            .metrics
            .disks
            .iter()
            .fold(0, |sum, disk| sum.saturating_add(disk.total_bytes));
        let used: u64 = point
            .metrics
            .disks
            .iter()
            .fold(0, |sum, disk| sum.saturating_add(disk.used_bytes));
        out.push_str(&format!(
            "{},{},{},{},{:.1},{},{},{},{},{:.2},{:.2},{:.2},{},{},{},{},{}\n",
            csv_field(id),
            csv_field(name),
            point.received_at,
            point.sent_at,
            point.metrics.cpu_pct,
            point.metrics.ram_used,
            point.metrics.ram_total,
            point.metrics.swap_used,
            point.metrics.swap_total,
            point.metrics.load[0],
            point.metrics.load[1],
            point.metrics.load[2],
            point.metrics.uptime_secs,
            point.metrics.net_up_bps,
            point.metrics.net_down_bps,
            total,
            used,
        ));
    }
    out
}

fn csv_field(value: &str) -> String {
    if value.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

/// Constrói o exposition format do Prometheus a partir dos Nodes agregados.
/// Cada série tem labels explícitos; percentuais não são somados entre hosts.
pub fn prometheus(rows: &[Value], enabled: bool) -> String {
    let mut out = String::new();
    out.push_str("# HELP cobaltdeck_infrastructure_enabled Data Center Mode habilitado (1) ou não (0).\n");
    out.push_str("# TYPE cobaltdeck_infrastructure_enabled gauge\n");
    out.push_str(&format!(
        "cobaltdeck_infrastructure_enabled {}\n",
        u8::from(enabled)
    ));
    out.push_str("# HELP cobaltdeck_node_info Identidade e estado de cada Node.\n");
    out.push_str("# TYPE cobaltdeck_node_info gauge\n");
    for row in rows {
        let node = label(row.get("node_id").and_then(Value::as_str).unwrap_or(""));
        let name = label(row.get("name").and_then(Value::as_str).unwrap_or(""));
        let status = label(row.get("status").and_then(Value::as_str).unwrap_or("unknown"));
        let platform = label(row.get("platform").and_then(Value::as_str).unwrap_or(""));
        out.push_str(&format!(
            "cobaltdeck_node_info{{node=\"{node}\",name=\"{name}\",status=\"{status}\",platform=\"{platform}\"}} 1\n"
        ));
    }
    let metrics = [
        ("cobaltdeck_node_cpu_percent", "cpu_pct", "Uso de CPU do Node em percentual."),
        ("cobaltdeck_node_ram_used_bytes", "ram_used", "Memória RAM usada em bytes."),
        ("cobaltdeck_node_ram_total_bytes", "ram_total", "Memória RAM total em bytes."),
        ("cobaltdeck_node_net_up_bps", "net_up_bps", "Tráfego de saída em bytes por segundo."),
        ("cobaltdeck_node_net_down_bps", "net_down_bps", "Tráfego de entrada em bytes por segundo."),
        ("cobaltdeck_node_uptime_seconds", "uptime_secs", "Uptime do Node em segundos."),
        ("cobaltdeck_node_storage_total_bytes", "storage_total_bytes", "Storage total reportado em bytes."),
        ("cobaltdeck_node_storage_used_bytes", "storage_used_bytes", "Storage usado reportado em bytes."),
    ];
    for (metric, field, help) in metrics {
        let present = rows.iter().any(|row| row.get(field).and_then(Value::as_f64).is_some());
        if !present {
            continue;
        }
        out.push_str(&format!("# HELP {metric} {help}\n# TYPE {metric} gauge\n"));
        for row in rows {
            let Some(value) = row.get(field).and_then(Value::as_f64) else {
                continue;
            };
            if !value.is_finite() {
                continue;
            }
            let node = label(row.get("node_id").and_then(Value::as_str).unwrap_or(""));
            let name = label(row.get("name").and_then(Value::as_str).unwrap_or(""));
            out.push_str(&format!(
                "{metric}{{node=\"{node}\",name=\"{name}\"}} {value}\n"
            ));
        }
    }
    out
}

fn label(value: &str) -> String {
    value
        .chars()
        .take(128)
        .flat_map(|c| match c {
            '\\' => "\\\\".chars().collect::<Vec<_>>(),
            '"' => "\\\"".chars().collect(),
            '\n' => "\\n".chars().collect(),
            '\r' => "\\r".chars().collect(),
            _ => vec![c],
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn point(now: i64) -> MetricPoint {
        MetricPoint {
            received_at: now,
            sent_at: now - 1,
            system: super::super::protocol::AgentSystemInfo {
                hostname: "node".into(),
                ..Default::default()
            },
            metrics: super::super::protocol::NodeMetrics {
                cpu_pct: 25.5,
                ram_used: 400,
                ram_total: 1000,
                swap_used: 0,
                swap_total: 0,
                load: [0.1, 0.2, 0.3],
                uptime_secs: 99,
                net_up_bps: 10,
                net_down_bps: 20,
                disks: vec![super::super::protocol::DiskMetric {
                    name: "sda".into(),
                    mount_point: "/".into(),
                    fs_type: "ext4".into(),
                    total_bytes: 1000,
                    used_bytes: 400,
                    available_bytes: 600,
                    removable: false,
                }],
            },
        }
    }

    #[test]
    fn csv_tem_cabecalho_e_escapa_campos() {
        let csv = metrics_csv(&[(
            "nd_1".into(),
            "web, \"principal\"".into(),
            point(100),
        )]);
        assert!(csv.starts_with("node_id,node_name,received_at"));
        assert!(csv.contains("\"web, \"\"principal\"\"\""));
        assert!(csv.contains(",25.5,400,1000,"));
        assert!(csv.ends_with("\n"));
    }

    #[test]
    fn prometheus_escapa_labels_e_nao_soma_percentuais() {
        let rows = vec![json!({
            "node_id": "nd_1", "name": "a\"b", "status": "online", "platform": "linux",
            "cpu_pct": 12.5, "ram_used": 100.0, "ram_total": 200.0,
            "storage_total_bytes": 10.0, "storage_used_bytes": 5.0,
        })];
        let text = prometheus(&rows, true);
        assert!(text.contains("cobaltdeck_infrastructure_enabled 1"));
        assert!(text.contains("name=\"a\\\"b\""));
        assert!(text.contains("cobaltdeck_node_cpu_percent{node=\"nd_1\",name=\"a\\\"b\"} 12.5"));
        assert_eq!(text.matches("cobaltdeck_node_cpu_percent{").count(), 1);
        assert!(!text.contains("cobaltdeck_node_ram_total_bytes") || text.contains("200"));
    }
}
