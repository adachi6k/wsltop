use crate::command;
use crate::model::{ContainerProcessUsage, EnvironmentKind, ResourceKind, ResourceUsage};
use serde::Deserialize;
use std::error::Error;
use std::io;
use std::time::Duration;

#[derive(Debug, Deserialize)]
struct RawDockerStat {
    #[serde(rename = "CPUPerc")]
    cpu_percent: String,
    #[serde(rename = "ID")]
    id: String,
    #[serde(rename = "MemUsage")]
    memory_usage: String,
    #[serde(rename = "Name")]
    name: String,
}

#[derive(Debug, Clone, Default)]
pub struct DockerUsage {
    /// A successful stats response, including an empty one. Missing CLI/daemon
    /// observations stay unavailable rather than implying zero containers.
    pub available: bool,
    pub cpu_probes: Vec<crate::guest_cpu::Probe>,
    pub resources: Vec<ContainerProcessUsage>,
    pub warnings: Vec<String>,
}

/// Return exact ID candidates from cgroupfs components and systemd scopes.
pub fn cgroup_container_ids(cgroups: &str) -> impl Iterator<Item = &str> {
    cgroups
        .split(['\n', '\0'])
        .filter_map(|line| {
            let mut fields = line.splitn(3, ':');
            fields.next()?.parse::<u32>().ok()?;
            fields.next()?;
            fields.next()
        })
        .flat_map(|path| path.rsplit('/'))
        .filter_map(|component| {
            let id = component
                .strip_prefix("docker-")
                .and_then(|scope| scope.strip_suffix(".scope"))
                .unwrap_or(component);
            (id.len() == 64
                && id
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
            .then_some(id)
        })
}

pub fn attach_wsl_processes(
    rows: &mut Vec<ResourceUsage>,
    containers: &mut [ContainerProcessUsage],
) {
    let mut matches: std::collections::HashMap<_, _> = containers
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let fallback = item.details_failed || item.processes.is_empty();
            (item.resource.id.clone(), (index, fallback, false))
        })
        .collect();
    if matches.is_empty() {
        return;
    }
    rows.retain(|row| {
        let Some(id) = row
            .docker_container_ids
            .iter()
            .find(|id| matches.contains_key(*id))
        else {
            return true;
        };
        let (index, fallback, replaced) = matches.get_mut(id).unwrap();
        if *fallback {
            let container = &mut containers[*index];
            if !*replaced {
                container.processes.clear();
                *replaced = true;
            }
            let mut child = row.clone();
            child.environment = EnvironmentKind::Docker;
            child.kind = ResourceKind::Process;
            child.container_id = Some(container.resource.id.clone());
            child.docker_container_ids.clear();
            child.source = Some(
                crate::buildkit::distro(row)
                    .map_or_else(|| "wsl".into(), |distro| format!("wsl:{distro}")),
            );
            container.processes.push(child);
        }
        false
    });
}

#[cfg(test)]
#[test]
fn nested_buildkit_like_path_prefers_inner_container_and_refreshes_failed_details() {
    let outer = "a".repeat(64);
    let inner = "b".repeat(64);
    let stale = crate::query::tests::row("exited", 1.0, 2);
    let container = |id: &str| {
        let mut resource = stale.clone();
        resource.id = id.into();
        ContainerProcessUsage {
            resource,
            processes: vec![stale.clone()],
            details_failed: false,
            host_pids: Vec::new(),
        }
    };
    let mut containers = [container(&outer), container(&inner)];
    containers[1].details_failed = true;
    let mut task = stale.clone();
    task.name = "plan9".into();
    task.kind = ResourceKind::Infra;
    task.environment = EnvironmentKind::Docker;
    task.source = Some(format!("buildkit:docker-desktop:{outer}"));
    task.docker_container_ids =
        cgroup_container_ids(&format!("0::/docker/buildkit/{outer}/{inner}/child"))
            .map(str::to_owned)
            .collect();
    attach_wsl_processes(&mut vec![task], &mut containers);
    assert_eq!(
        containers[0].processes.as_slice(),
        std::slice::from_ref(&stale)
    );
    let child = &containers[1].processes[0];
    assert_eq!(containers[1].processes.len(), 1);
    assert_eq!(child.kind, ResourceKind::Process);
    assert_eq!(child.source.as_deref(), Some("wsl:docker-desktop"));
    let json = serde_json::to_value(child).unwrap();
    assert_eq!(json["container_id"], inner);
    assert!(json.get("docker_container_ids").is_none());
    attach_wsl_processes(&mut Vec::new(), &mut containers);
    assert_eq!(containers[1].processes[0].name, "plan9");
}

pub fn usage(host_logical_cpu_count: u32) -> Result<(DockerUsage, bool), Box<dyn Error>> {
    let result = aggregate_usage(host_logical_cpu_count)?;
    Ok(with_details(result, |result| {
        populate_processes(result, host_logical_cpu_count)
    }))
}

fn with_details(
    mut result: DockerUsage,
    populate: impl FnOnce(&mut DockerUsage),
) -> (DockerUsage, bool) {
    // Detail failures do not invalidate successfully collected aggregate rows.
    let complete = result.available && result.warnings.is_empty();
    populate(&mut result);
    (result, complete)
}

pub fn aggregate_usage(host_logical_cpu_count: u32) -> Result<DockerUsage, Box<dyn Error>> {
    if host_logical_cpu_count == 0 {
        return Ok(DockerUsage::default());
    }
    let output = match command::output_with_timeout(
        command::CommandSpec::new(
            "docker",
            &[
                "stats",
                "--no-stream",
                "--no-trunc",
                "--format",
                "{{json .}}",
            ],
        ),
        Duration::from_secs(5),
    ) {
        Ok(output) => output,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(DockerUsage::default()),
        Err(error) => return Err(error.into()),
    };
    if !output.status.success() {
        if daemon_unavailable(&output.stderr) {
            return Ok(DockerUsage::default());
        }
        return Err(format!(
            "docker stats failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )
        .into());
    }
    let mut result = parse_usage(&output.stdout, host_logical_cpu_count)?;
    result.cpu_probes = crate::guest_cpu::collect(
        "docker",
        &result
            .resources
            .iter()
            .map(|r| r.resource.id.as_str())
            .collect::<Vec<_>>(),
    );
    Ok(result)
}

fn parse_usage(input: &[u8], host_cpu_count: u32) -> Result<DockerUsage, Box<dyn Error>> {
    Ok(DockerUsage {
        available: true,
        resources: parse_stats(input, host_cpu_count)?
            .into_iter()
            .map(|resource| ContainerProcessUsage {
                resource,
                processes: Vec::new(),
                details_failed: false,
                host_pids: Vec::new(),
            })
            .collect(),
        ..DockerUsage::default()
    })
}

pub fn populate_processes(result: &mut DockerUsage, host_logical_cpu_count: u32) {
    for start in (0..result.resources.len()).step_by(4) {
        let end = (start + 4).min(result.resources.len());
        let targets: Vec<_> = result.resources[start..end]
            .iter()
            .map(|item| (item.resource.id.clone(), item.resource.name.clone()))
            .collect();
        let collected = std::thread::scope(|scope| {
            targets
                .iter()
                .map(|(id, _)| {
                    scope.spawn(move || {
                        container_processes(id, host_logical_cpu_count)
                            .map_err(|error| error.to_string())
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|handle| {
                    handle
                        .join()
                        .unwrap_or_else(|_| Err("Docker detail worker panicked".to_string()))
                })
                .collect::<Vec<_>>()
        });
        for (offset, processes) in collected.into_iter().enumerate() {
            let container = &mut result.resources[start + offset];
            container.details_failed = processes.is_err();
            match processes {
                Ok(processes) => container.processes = processes,
                Err(error) => result.warnings.push(format!(
                    "Docker container {} process attribution unavailable: {error}",
                    targets[offset].1
                )),
            }
        }
    }
}

fn container_processes(
    id: &str,
    host_logical_cpu_count: u32,
) -> Result<Vec<ResourceUsage>, Box<dyn Error>> {
    let mut last_error = String::new();
    for columns in [
        "pid,ppid,pcpu,rss,time,comm,args",
        "pid,ppid,pcpu,rss,comm,args",
    ] {
        let output = command::output_with_timeout(
            command::CommandSpec::new("docker", &["top", id, "-eo", columns]),
            Duration::from_secs(5),
        )?;
        if output.status.success() {
            match parse_top(&output.stdout, id, host_logical_cpu_count) {
                Ok(processes) => return Ok(processes),
                Err(error) => last_error = error.to_string(),
            }
        } else {
            last_error = format!(
                "docker top failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
    }
    Err(last_error.into())
}

fn parse_top(
    input: &[u8],
    container_id: &str,
    host_cpu_count: u32,
) -> Result<Vec<ResourceUsage>, Box<dyn Error>> {
    if host_cpu_count == 0 {
        return Err("host logical CPU count is zero".into());
    }
    let text = std::str::from_utf8(input)?;
    let mut lines = text.lines();
    let header: Vec<_> = lines
        .next()
        .ok_or("docker top output is empty")?
        .split_whitespace()
        .collect();
    if header.len() < 6
        || !header[0].eq_ignore_ascii_case("PID")
        || !header[1].eq_ignore_ascii_case("PPID")
        || !matches!(header[2].to_ascii_uppercase().as_str(), "%CPU" | "PCPU")
        || !header[3].eq_ignore_ascii_case("RSS")
    {
        return Err("unsupported docker top columns".into());
    }
    let has_time = header
        .get(4)
        .is_some_and(|column| column.eq_ignore_ascii_case("TIME"));
    let command_index = if has_time { 5 } else { 4 };
    let args_index = command_index + 1;
    lines
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            if fields.len() <= args_index {
                return Err(format!("malformed docker top process row: {line:?}").into());
            }
            let pid = fields[0].parse::<u32>()?;
            let ppid = fields[1].parse::<u32>()?;
            let cpu = fields[2].parse::<f64>()?;
            let rss_kib = fields[3].parse::<u64>()?;
            if !cpu.is_finite() || cpu < 0.0 {
                return Err("invalid docker top CPU percentage".into());
            }
            let cpu_time_seconds = if has_time {
                Some(parse_cpu_time(fields[4])?)
            } else {
                None
            };
            let command = fields[command_index];
            let args = fields[args_index..].join(" ");
            Ok(ResourceUsage {
                environment: EnvironmentKind::Docker,
                source: Some(container_id.to_string()),
                kind: ResourceKind::Process,
                id: format!("{container_id}:{pid}"),
                pid: Some(pid),
                start_id: None,
                docker_container_ids: Vec::new(),
                container_id: None,
                ppid: Some(ppid),
                name: command.to_string(),
                args: Some(args),
                cpu_percent: cpu / host_cpu_count as f64,
                cpu_time_seconds,
                memory_bytes: rss_kib.saturating_mul(1024),
            })
        })
        .collect()
}

fn parse_cpu_time(value: &str) -> Result<f64, Box<dyn Error>> {
    let (days, clock) = value
        .split_once('-')
        .map_or(Ok((0_u64, value)), |(days, clock)| {
            Ok::<_, Box<dyn Error>>((days.parse::<u64>()?, clock))
        })?;
    let fields: Vec<_> = clock.split(':').collect();
    let seconds = match fields.as_slice() {
        [minutes, seconds] => minutes.parse::<u64>()? as f64 * 60.0 + seconds.parse::<f64>()?,
        [hours, minutes, seconds] => {
            hours.parse::<u64>()? as f64 * 3600.0
                + minutes.parse::<u64>()? as f64 * 60.0
                + seconds.parse::<f64>()?
        }
        _ => return Err("invalid process CPU time".into()),
    } + days as f64 * 86_400.0;
    if !seconds.is_finite() || seconds < 0.0 {
        return Err("invalid process CPU time".into());
    }
    Ok(seconds)
}

fn daemon_unavailable(stderr: &[u8]) -> bool {
    let message = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    message.contains("failed to connect to the docker api")
        || message.contains("cannot connect to the docker daemon")
        || message.contains("error during connect")
        || message.contains("is the docker daemon running")
}

fn parse_stats(input: &[u8], host_cpu_count: u32) -> Result<Vec<ResourceUsage>, Box<dyn Error>> {
    let text = std::str::from_utf8(input)?;
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let raw: RawDockerStat = serde_json::from_str(line)?;
            Ok(ResourceUsage {
                environment: EnvironmentKind::Docker,
                source: None,
                kind: ResourceKind::Container,
                id: raw.id,
                pid: None,
                start_id: None,
                docker_container_ids: Vec::new(),
                container_id: None,
                ppid: None,
                name: raw.name,
                args: None,
                cpu_percent: parse_percent(&raw.cpu_percent)? / host_cpu_count as f64,
                cpu_time_seconds: None,
                memory_bytes: parse_memory(&raw.memory_usage)?,
            })
        })
        .collect()
}

fn parse_percent(value: &str) -> Result<f64, Box<dyn Error>> {
    let value = value.trim().strip_suffix('%').ok_or("missing %")?;
    let value = value.trim().parse::<f64>()?;
    if !value.is_finite() || value < 0.0 {
        return Err("invalid CPU percentage".into());
    }
    Ok(value)
}

fn parse_memory(value: &str) -> Result<u64, Box<dyn Error>> {
    let used = value.split_once('/').map_or(value, |(used, _)| used).trim();
    let split = used.find(|character: char| !character.is_ascii_digit() && character != '.');
    let (number, unit) = split.map_or((used, "B"), |index| used.split_at(index));
    let amount = number.trim().parse::<f64>()?;
    let multiplier = match unit.trim() {
        "B" => 1.0,
        "kB" | "KB" => 1_000.0,
        "MB" => 1_000_000.0,
        "GB" => 1_000_000_000.0,
        "KiB" => 1024.0,
        "MiB" => 1024.0 * 1024.0,
        "GiB" => 1024.0 * 1024.0 * 1024.0,
        unit => return Err(format!("unsupported memory unit {unit:?}").into()),
    };
    if !amount.is_finite() || amount < 0.0 {
        return Err("invalid memory value".into());
    }
    Ok((amount * multiplier).round() as u64)
}

#[cfg(test)]
mod tests {
    #[test]
    fn detail_failures_preserve_aggregate_availability() {
        let row = super::parse_stats(
            br#"{"ID":"abcdef","Name":"web","CPUPerc":"32.00%","MemUsage":"12.5MiB / 1GiB"}"#,
            16,
        )
        .unwrap()
        .remove(0);
        let usage = super::DockerUsage {
            available: true,
            cpu_probes: Vec::new(),
            resources: vec![crate::model::ContainerProcessUsage {
                resource: row,
                processes: vec![],
                details_failed: false,
                host_pids: vec![],
            }],
            warnings: vec![],
        };
        let (mut usage, complete) = super::with_details(usage, |usage| {
            usage.warnings.push("docker top failed".into())
        });
        assert!(complete);
        assert_eq!(usage.resources[0].resource.memory_bytes, 13_107_200);
        assert_eq!(usage.warnings, ["docker top failed"]);
        usage.warnings = vec!["aggregate incomplete".into()];
        assert!(!super::with_details(usage, |_| {}).1);
        assert!(!super::with_details(super::DockerUsage::default(), |_| {}).1);
    }

    use super::{daemon_unavailable, parse_cpu_time, parse_stats, parse_top};
    use crate::model::{EnvironmentKind, ResourceKind};

    #[test]
    fn successful_empty_stats_are_available_without_containers() {
        for input in [b"".as_slice(), b" \r\n\t"] {
            let usage = super::parse_usage(input, 16).unwrap();
            assert!(usage.available);
            assert!(usage.resources.is_empty());
            assert!(super::with_details(usage, |_| {}).1);
        }
        assert!(!super::with_details(super::DockerUsage::default(), |_| {}).1);
        for input in [b"not json".as_slice(), b"{}", b"null", b"\xff"] {
            assert!(super::parse_usage(input, 16).is_err());
        }
    }

    #[test]
    fn parses_and_normalizes_docker_stats() {
        let input = br#"{"ID":"abcdef","Name":"web","CPUPerc":"32.00%","MemUsage":"12.5MiB / 1GiB"}
{"ID":"123456","Name":"db","CPUPerc":"0.00%","MemUsage":"1GB / 2GB"}"#;
        let rows = parse_stats(input, 16).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].environment, EnvironmentKind::Docker);
        assert_eq!(rows[0].kind, ResourceKind::Container);
        assert_eq!(rows[0].cpu_percent, 2.0);
        assert_eq!(rows[0].memory_bytes, 13_107_200);
    }

    #[test]
    fn recognizes_unavailable_docker_daemon_messages() {
        for message in [
            "failed to connect to the docker API at unix:///var/run/docker.sock",
            "Cannot connect to the Docker daemon at unix:///var/run/docker.sock",
            "error during connect: this error may indicate that the docker daemon is not running",
        ] {
            assert!(daemon_unavailable(message.as_bytes()));
        }
        assert!(!daemon_unavailable(b"docker stats: unknown flag --bad"));
    }

    #[test]
    fn parses_docker_top_and_normalizes_host_cpu() {
        let input =
            b"PID PPID %CPU RSS COMMAND COMMAND\n42 1 499.2 2048 cc1plus cc1plus -O2 source.cc\n";
        let rows = parse_top(input, "abcdef", 16).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].pid, Some(42));
        assert_eq!(rows[0].ppid, Some(1));
        assert_eq!(rows[0].name, "cc1plus");
        assert_eq!(rows[0].args.as_deref(), Some("cc1plus -O2 source.cc"));
        assert_eq!(rows[0].cpu_percent, 31.2);
        assert_eq!(rows[0].memory_bytes, 2_097_152);
        assert_eq!(rows[0].cpu_time_seconds, None);
    }

    #[test]
    fn parses_docker_top_cpu_time() {
        let input = b"PID PPID %CPU RSS TIME COMMAND COMMAND\n42 1 499.2 2048 01:02:03 cc1plus cc1plus -O2 source.cc\n";
        let rows = parse_top(input, "abcdef", 16).unwrap();
        assert_eq!(rows[0].name, "cc1plus");
        assert_eq!(rows[0].cpu_time_seconds, Some(3_723.0));
        assert_eq!(parse_cpu_time("2-01:02:03").unwrap(), 176_523.0);
    }

    #[test]
    fn rejects_malformed_or_unsupported_docker_top() {
        assert!(parse_top(b"PID COMMAND\n1 init\n", "id", 8).is_err());
        assert!(parse_top(b"PID PPID %CPU RSS COMMAND COMMAND\nbad row\n", "id", 8).is_err());
    }
}
