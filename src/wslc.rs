use crate::command;
use crate::model::{ContainerProcessUsage, EnvironmentKind, ResourceKind, ResourceUsage};
use serde::Deserialize;
use std::error::Error;
use std::io;
use std::time::Duration;

#[derive(Debug, Deserialize)]
struct RawWslcStat {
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
pub struct WslcUsage {
    /// A successful stats command, including an empty result; false if absent.
    pub available: bool,
    pub cpu_probes: Vec<crate::guest_cpu::Probe>,
    pub resources: Vec<ResourceUsage>,
    pub process_resources: Vec<ContainerProcessUsage>,
    pub warnings: Vec<String>,
}

/// Return current WSLC container usage normalized to the Windows-host CPU scale.
///
/// `wslc stats` reports CPU in the container convention where one fully busy
/// logical CPU is approximately 100%. wsltop divides that value by the Windows
/// host logical CPU count so that all host logical CPUs busy is 100%.
pub fn usage(host_logical_cpu_count: u32) -> Result<(WslcUsage, bool), Box<dyn Error>> {
    let result = aggregate_usage(host_logical_cpu_count)?;
    Ok(with_details(result, |result| {
        populate_processes(result, host_logical_cpu_count)
    }))
}

fn with_details(mut result: WslcUsage, populate: impl FnOnce(&mut WslcUsage)) -> (WslcUsage, bool) {
    // Detail failures do not invalidate successfully collected aggregate rows.
    let complete = result.available && result.warnings.is_empty();
    populate(&mut result);
    (result, complete)
}

pub fn aggregate_usage(host_logical_cpu_count: u32) -> Result<WslcUsage, Box<dyn Error>> {
    if host_logical_cpu_count == 0 {
        return Ok(WslcUsage::default());
    }

    let output = match command::output_with_timeout(
        command::CommandSpec::new("wslc.exe", &["stats", "--format", "json", "--no-trunc"]),
        Duration::from_secs(5),
    ) {
        Ok(output) => output,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(WslcUsage::default()),
        Err(e) => return Err(e.into()),
    };

    if !output.status.success() {
        return Err(format!(
            "wslc.exe stats failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )
        .into());
    }

    let mut result = parse_stats(&output.stdout, host_logical_cpu_count)?;
    result.cpu_probes = crate::guest_cpu::collect(
        "wslc.exe",
        &result
            .resources
            .iter()
            .map(|resource| resource.id.as_str())
            .collect::<Vec<_>>(),
    );
    Ok(result)
}

fn parse_stats(input: &[u8], host_logical_cpu_count: u32) -> Result<WslcUsage, Box<dyn Error>> {
    // Older WSLC versions return an array. WSLC 3.0.3 returns a stream of
    // objects, with no output when there are no running containers.
    let raw: Vec<RawWslcStat> =
        if input.iter().find(|byte| !byte.is_ascii_whitespace()) == Some(&b'[') {
            serde_json::from_slice(input)?
        } else {
            serde_json::Deserializer::from_slice(input)
                .into_iter::<RawWslcStat>()
                .collect::<Result<_, _>>()?
        };
    let mut result = Vec::with_capacity(raw.len());
    let mut warnings = Vec::new();

    for container in raw {
        let cpu_native = match parse_percent(&container.cpu_percent) {
            Ok(value) => value,
            Err(e) => {
                warnings.push(format!(
                    "skipping WSLC container {}: invalid CPU percentage {:?}: {e}",
                    container.name, container.cpu_percent
                ));
                continue;
            }
        };

        let memory_bytes = match parse_memory_usage(&container.memory_usage) {
            Ok(value) => value,
            Err(e) => {
                warnings.push(format!(
                    "WSLC container {} has invalid memory usage {:?}: {e}",
                    container.name, container.memory_usage
                ));
                0
            }
        };

        result.push(ResourceUsage {
            environment: EnvironmentKind::WslContainer,
            source: None,
            kind: ResourceKind::Container,
            id: container.id,
            pid: None,
            start_id: None,
            docker_container_ids: Vec::new(),
            container_id: None,
            ppid: None,
            name: container.name,
            args: None,
            cpu_percent: cpu_native / host_logical_cpu_count as f64,
            cpu_time_seconds: None,
            memory_bytes,
        });
    }

    Ok(WslcUsage {
        available: true,
        cpu_probes: Vec::new(),
        resources: result,
        process_resources: Vec::new(),
        warnings,
    })
}

pub fn populate_processes(result: &mut WslcUsage, host_logical_cpu_count: u32) {
    let previous = std::mem::take(&mut result.process_resources);
    result.process_resources.clear();
    for start in (0..result.resources.len()).step_by(4) {
        let end = (start + 4).min(result.resources.len());
        let targets = &result.resources[start..end];
        let collected = std::thread::scope(|scope| {
            targets
                .iter()
                .map(|resource| {
                    scope.spawn(move || {
                        container_processes(&resource.id, host_logical_cpu_count)
                            .map_err(|error| error.to_string())
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|handle| {
                    handle
                        .join()
                        .unwrap_or_else(|_| Err("WSLC detail worker panicked".to_string()))
                })
                .collect::<Vec<_>>()
        });
        for (resource, processes) in targets.iter().zip(collected) {
            let processes = processes.unwrap_or_else(|error| {
                result.warnings.push(format!(
                    "WSLC container {} process attribution unavailable: {error}",
                    resource.name
                ));
                previous
                    .iter()
                    .find(|old| old.resource.id == resource.id)
                    .map_or_else(Vec::new, |old| old.processes.clone())
            });
            result.process_resources.push(ContainerProcessUsage {
                resource: resource.clone(),
                processes,
                details_failed: false,
                host_pids: Vec::new(),
            });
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
            command::CommandSpec::new("wslc.exe", &["exec", id, "ps", "-eo", columns]),
            Duration::from_secs(5),
        )?;
        if output.status.success() {
            match parse_processes(&output.stdout, id, host_logical_cpu_count) {
                Ok(processes) => return Ok(processes),
                Err(error) => last_error = error.to_string(),
            }
        } else {
            last_error = format!(
                "wslc.exe exec ps failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
    }
    Err(last_error.into())
}

fn parse_processes(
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
        .ok_or("WSLC ps output is empty")?
        .split_whitespace()
        .collect();
    if header.len() < 6
        || !header[0].eq_ignore_ascii_case("PID")
        || !header[1].eq_ignore_ascii_case("PPID")
        || header[2] != "%CPU"
        || !header[3].eq_ignore_ascii_case("RSS")
    {
        return Err("unsupported WSLC ps columns".into());
    }
    let has_time = header
        .get(4)
        .is_some_and(|column| column.eq_ignore_ascii_case("TIME"));
    let command_index = if has_time { 5 } else { 4 };
    let args_index = command_index + 1;
    lines
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            if fields.len() <= args_index {
                return Some(Err(format!("malformed WSLC process row: {line:?}").into()));
            }
            let pid = match fields[0].parse::<u32>() {
                Ok(pid) => pid,
                Err(error) => return Some(Err(error.into())),
            };
            let ppid = match fields[1].parse::<u32>() {
                Ok(ppid) => ppid,
                Err(error) => return Some(Err(error.into())),
            };
            // Exclude the short-lived ps injected by this collector.
            if ppid == 0 && fields[command_index] == "ps" {
                return None;
            }
            let cpu = match fields[2].parse::<f64>() {
                Ok(cpu) if cpu.is_finite() && cpu >= 0.0 => cpu,
                _ => return Some(Err("invalid WSLC process CPU percentage".into())),
            };
            let rss_kib = match fields[3].parse::<u64>() {
                Ok(rss) => rss,
                Err(error) => return Some(Err(error.into())),
            };
            let cpu_time_seconds = if has_time {
                match parse_cpu_time(fields[4]) {
                    Ok(value) => Some(value),
                    Err(error) => return Some(Err(error)),
                }
            } else {
                None
            };
            Some(Ok(ResourceUsage {
                environment: EnvironmentKind::WslContainer,
                source: Some(container_id.to_string()),
                kind: ResourceKind::Process,
                id: format!("{container_id}:{pid}"),
                pid: Some(pid),
                start_id: None,
                docker_container_ids: Vec::new(),
                container_id: None,
                ppid: Some(ppid),
                name: fields[command_index].to_string(),
                args: Some(fields[args_index..].join(" ")),
                cpu_percent: cpu / host_cpu_count as f64,
                cpu_time_seconds,
                memory_bytes: rss_kib.saturating_mul(1024),
            }))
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

fn parse_percent(value: &str) -> Result<f64, Box<dyn Error>> {
    let number = value
        .trim()
        .strip_suffix('%')
        .ok_or("percentage does not end in %")?
        .trim()
        .parse::<f64>()?;
    if !number.is_finite() || number < 0.0 {
        return Err("percentage is not a finite non-negative number".into());
    }
    Ok(number)
}

fn parse_memory_usage(value: &str) -> Result<u64, Box<dyn Error>> {
    let used = value
        .split_once('/')
        .map(|(used, _limit)| used)
        .unwrap_or(value)
        .trim();
    parse_size_bytes(used)
}

fn parse_size_bytes(value: &str) -> Result<u64, Box<dyn Error>> {
    let value = value.trim();
    let amount_end = value
        .trim_end_matches(|character: char| character.is_ascii_alphabetic())
        .len();
    let (amount, unit) = value.split_at(amount_end);
    let amount = amount.trim().parse::<f64>()?;
    let unit = if unit.is_empty() { "B" } else { unit };
    if !amount.is_finite() || amount < 0.0 {
        return Err("size is not a finite non-negative number".into());
    }

    let multiplier = match unit {
        "B" => 1.0,
        "KiB" => 1024.0,
        "MiB" => 1024.0 * 1024.0,
        "GiB" => 1024.0 * 1024.0 * 1024.0,
        "TiB" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        "kB" | "KB" => 1000.0,
        "MB" => 1000.0 * 1000.0,
        "GB" => 1000.0 * 1000.0 * 1000.0,
        "TB" => 1000.0 * 1000.0 * 1000.0 * 1000.0,
        _ => return Err(format!("unsupported size unit {unit:?}").into()),
    };

    let bytes = amount * multiplier;
    if bytes > u64::MAX as f64 {
        return Err("size exceeds u64".into());
    }
    Ok(bytes.round() as u64)
}

#[cfg(test)]
mod tests {
    #[test]
    fn detail_failures_preserve_aggregate_availability() {
        let mut row = crate::snapshot_store::tests::snapshot(1.0)
            .query_source
            .unwrap()
            .resources
            .remove(0);
        row.environment = crate::model::EnvironmentKind::WslContainer;
        row.kind = crate::model::ResourceKind::Container;
        row.memory_bytes = 4096;
        let usage = super::WslcUsage {
            available: true,
            resources: vec![row],
            ..Default::default()
        };
        let (mut usage, complete) = super::with_details(usage, |usage| {
            usage.warnings.push("wslc exec ps failed".into())
        });
        assert!(complete);
        assert_eq!(usage.resources[0].memory_bytes, 4096);
        assert_eq!(usage.warnings, ["wslc exec ps failed"]);
        usage.warnings = vec!["aggregate incomplete".into()];
        assert!(!super::with_details(usage, |_| {}).1);
        assert!(!super::with_details(super::WslcUsage::default(), |_| {}).1);
    }

    use super::{
        parse_cpu_time, parse_memory_usage, parse_percent, parse_processes, parse_size_bytes,
        parse_stats,
    };

    #[test]
    fn parses_legacy_arrays_and_current_json_streams() {
        let first =
            r#"{"CPUPerc":"32.00%","ID":"first","MemUsage":"2.5MiB / 16GiB","Name":"build"}"#;
        let second =
            r#"{"CPUPerc":"16.00%","ID":"second","MemUsage":"64kB / 16GiB","Name":"worker"}"#;
        for input in [
            format!("[\n{first},\n{second}\n]\r\n"),
            format!("{first}\r\n{second}\r\n"),
        ] {
            let usage = parse_stats(input.as_bytes(), 16).unwrap();
            assert!(usage.available);
            assert!(usage.warnings.is_empty());
            assert_eq!(usage.resources.len(), 2);
            assert_eq!(usage.resources[0].id, "first");
            assert_eq!(usage.resources[0].name, "build");
            assert_eq!(usage.resources[0].cpu_percent, 2.0);
            assert_eq!(usage.resources[0].memory_bytes, 2_621_440);
            assert_eq!(usage.resources[1].id, "second");
            assert_eq!(usage.resources[1].cpu_percent, 1.0);
            assert_eq!(usage.resources[1].memory_bytes, 64_000);
        }
        assert_eq!(
            parse_stats(first.as_bytes(), 16).unwrap().resources.len(),
            1
        );
    }

    #[test]
    fn successful_empty_stats_are_available_without_containers() {
        for input in [b"".as_slice(), b" \r\n\t", b"[]", b"[\r\n]"] {
            let usage = parse_stats(input, 16).unwrap();
            assert!(usage.available);
            assert!(usage.resources.is_empty());
            assert!(usage.warnings.is_empty());
            assert!(super::with_details(usage, |_| {}).1);
        }
        assert!(!super::with_details(super::WslcUsage::default(), |_| {}).1);
    }

    #[test]
    fn malformed_stats_are_not_treated_as_empty() {
        for input in [b"[".as_slice(), b"null", b"{}", b"not json", b"\xff"] {
            assert!(parse_stats(input, 16).is_err());
        }
        let valid = r#"{"CPUPerc":"0.00%","ID":"first","MemUsage":"0B / 0B","Name":"idle"}"#;
        assert!(parse_stats(format!("{valid}\r\n{{").as_bytes(), 16).is_err());
    }

    #[test]
    fn parses_wslc_cpu_percent() {
        assert!((parse_percent("100.29%").unwrap() - 100.29).abs() < 1e-9);
        assert!((parse_percent("3.02%").unwrap() - 3.02).abs() < 1e-9);
    }

    #[test]
    fn parses_wslc_memory_usage() {
        assert_eq!(
            parse_memory_usage("497.73 MiB / 15.56 GiB").unwrap(),
            (497.73_f64 * 1024.0 * 1024.0).round() as u64
        );
        assert_eq!(parse_memory_usage("0 B / 15.56 GiB").unwrap(), 0);
        assert_eq!(parse_memory_usage("0B / 0B").unwrap(), 0);
        assert_eq!(parse_memory_usage("2.5MiB / 16GiB").unwrap(), 2_621_440);
    }

    #[test]
    fn parses_binary_sizes() {
        assert_eq!(parse_size_bytes("1 KiB").unwrap(), 1024);
        assert_eq!(parse_size_bytes("1 GiB").unwrap(), 1024 * 1024 * 1024);
        assert_eq!(parse_size_bytes("1KiB").unwrap(), 1024);
        assert_eq!(parse_size_bytes("1.5MB").unwrap(), 1_500_000);
        assert_eq!(parse_size_bytes("42").unwrap(), 42);
    }

    #[test]
    fn rejects_invalid_memory_sizes() {
        for value in [
            "",
            "-1MiB",
            "NaN MiB",
            "inf B",
            "1XB",
            "1MiB extra",
            "1e100GiB",
        ] {
            assert!(parse_size_bytes(value).is_err(), "{value}");
        }
    }

    #[test]
    fn parses_wslc_processes_and_excludes_collector_ps() {
        let input = b"PID PPID %CPU RSS COMMAND COMMAND\n1 0 16.0 1024 cc1plus cc1plus -O2\n99 0 20.0 3864 ps ps -eo pid,ppid,pcpu,rss,comm,args\n";
        let rows = parse_processes(input, "abc", 16).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "cc1plus");
        assert_eq!(rows[0].cpu_percent, 1.0);
        assert_eq!(rows[0].memory_bytes, 1024 * 1024);
        assert_eq!(rows[0].cpu_time_seconds, None);
    }

    #[test]
    fn parses_wslc_process_cpu_time() {
        let input =
            b"PID PPID %CPU RSS TIME COMMAND COMMAND\n1 0 16.0 1024 12:34 cc1plus cc1plus -O2\n";
        let rows = parse_processes(input, "abc", 16).unwrap();
        assert_eq!(rows[0].cpu_time_seconds, Some(754.0));
        assert_eq!(parse_cpu_time("01:02:03").unwrap(), 3_723.0);
    }
}
