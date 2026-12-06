use crate::attribution::{AttributionTree, MappingStatus};
use crate::model::{EnvironmentKind, ResourceUsage};
use crate::monitor::MonitorSnapshot;
use std::fmt::Write;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CpuScale {
    #[default]
    Core,
    Host,
}

impl CpuScale {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "core" => Ok(Self::Core),
            "host" => Ok(Self::Host),
            _ => Err(format!(
                "invalid CPU scale {value:?}; expected core or host"
            )),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Core => "1 core = 100%",
            Self::Host => "whole host = 100%",
        }
    }

    fn value(self, host_wide: f64, cpus: u32) -> f64 {
        match self {
            Self::Core => host_wide * cpus as f64,
            Self::Host => host_wide,
        }
    }
}

pub fn flat(snapshot: &MonitorSnapshot, scale: CpuScale) -> String {
    flat_with_rows(snapshot, scale).0
}

/// Byte offsets bind TUI selection to source rows, never to parsed display text.
pub fn flat_with_rows(
    snapshot: &MonitorSnapshot,
    scale: CpuScale,
) -> (String, Vec<(usize, ResourceUsage)>) {
    let mut out = String::new();
    let mut rows = Vec::new();
    let show_container_processes = snapshot.resources.iter().any(|row| {
        matches!(
            row.environment,
            EnvironmentKind::Docker | EnvironmentKind::WslContainer
        ) && row.kind == crate::model::ResourceKind::Process
            && row.source.is_some()
    });
    let _ = writeln!(
        out,
        "Host logical CPUs: {} | CPU scale: {}",
        snapshot.host_logical_cpu_count,
        scale.label()
    );
    let _ = writeln!(
        out,
        "{:<7} {:<11} {:>12} {:>7} {:>9} {:>10} COMMAND",
        "ENV", "TYPE", "ID/PID", "CPU%", "MEM", "TIME+"
    );
    let _ = writeln!(out, "{}", "-".repeat(97));
    for row in &snapshot.resources {
        if matches!(
            row.environment,
            EnvironmentKind::Docker | EnvironmentKind::WslContainer
        ) && row.kind == crate::model::ResourceKind::Process
            && row.source.is_some()
        {
            continue;
        }
        rows.push((out.len(), row.clone()));
        let _ = writeln!(
            out,
            "{:<7} {:<11} {:>12} {:>6.2}% {:>9} {:>10}  {}",
            env_name(row.environment),
            row.kind.as_str(),
            display_id(row, &snapshot.tree),
            scale.value(row.cpu_percent, snapshot.host_logical_cpu_count),
            format_bytes(row.memory_bytes),
            format_cpu_time(row.cpu_time_seconds),
            display_name(row)
        );
        if matches!(
            row.environment,
            EnvironmentKind::Docker | EnvironmentKind::WslContainer
        ) && row.kind == crate::model::ResourceKind::Container
            && show_container_processes
        {
            let groups = if row.environment == EnvironmentKind::Docker {
                &snapshot.tree.docker_groups
            } else {
                &snapshot.tree.wslc_groups
            };
            if let Some(group) = groups.iter().find(|group| group.container.id == row.id) {
                let displayed: Vec<_> = snapshot
                    .resources
                    .iter()
                    .filter(|process| {
                        process.environment == row.environment
                            && process.kind == crate::model::ResourceKind::Process
                            && process.container_parent_id() == Some(row.id.as_str())
                    })
                    .collect();
                for process in &displayed {
                    rows.push((out.len(), (*process).clone()));
                    let _ = writeln!(
                        out,
                        "{:<7} {:<11} {:>12} {:>6.2}% {:>9} {:>10}    |- {}",
                        "",
                        "process",
                        display_id(process, &snapshot.tree),
                        scale.value(process.cpu_percent, snapshot.host_logical_cpu_count),
                        format_bytes(process.memory_bytes),
                        format_cpu_time(process.cpu_time_seconds),
                        container_child_name(process)
                    );
                }
                if group.children.len() > displayed.len() {
                    let displayed_ids: std::collections::HashSet<_> = displayed
                        .iter()
                        .map(|process| process.id.as_str())
                        .collect();
                    let omitted: Vec<_> = group
                        .children
                        .iter()
                        .filter(|process| !displayed_ids.contains(process.id.as_str()))
                        .collect();
                    let omitted_cpu: f64 = omitted.iter().map(|process| process.cpu_percent).sum();
                    let _ = writeln!(
                        out,
                        "{:<7} {:<11} {:>12} {:>6.2}% {:>9} {:>10}    |- {} more processes",
                        "",
                        "processes",
                        "-",
                        scale.value(omitted_cpu, snapshot.host_logical_cpu_count),
                        "-",
                        "-",
                        omitted.len()
                    );
                }
                let _ = writeln!(
                    out,
                    "{:<7} {:<11} {:>12} {:>6.2}% {:>9} {:>10}    `- unattributed",
                    "",
                    "residual",
                    "-",
                    scale.value(
                        group.unattributed_cpu_percent,
                        snapshot.host_logical_cpu_count
                    ),
                    "-",
                    "-"
                );
                if group.over_attributed_cpu_percent > 0.0 {
                    let _ = writeln!(
                        out,
                        "{:<7} {:<11} {:>12} {:>6.2}% {:>9} {:>10}    `- over-attributed",
                        "",
                        "residual",
                        "-",
                        scale.value(
                            group.over_attributed_cpu_percent,
                            snapshot.host_logical_cpu_count
                        ),
                        "-",
                        "-"
                    );
                }
            }
        }
    }
    (out, rows)
}

pub fn tree(snapshot: &MonitorSnapshot, scale: CpuScale) -> String {
    tree_model(
        &snapshot.tree,
        snapshot.host_logical_cpu_count,
        scale,
        snapshot.sort.key != crate::query::SortKey::Cpu,
    )
}

fn tree_model(
    tree: &AttributionTree,
    cpus: u32,
    scale: CpuScale,
    include_idle_windows: bool,
) -> String {
    let mut out = format!(
        "Host logical CPUs: {cpus} | CPU scale: {}\n\n",
        scale.label()
    );
    let active_applications: Vec<_> = tree
        .windows_applications
        .iter()
        .filter(|application| include_idle_windows || application.resource.cpu_percent > 0.0)
        .collect();
    if !active_applications.is_empty() {
        out.push_str("Windows applications\n");
        for (index, application) in active_applications.iter().enumerate() {
            let prefix = if index + 1 == active_applications.len() {
                "`-"
            } else {
                "|-"
            };
            let _ = writeln!(
                out,
                "{prefix} {:<11} {:<27} {:>7.2}% {:>10}",
                "application",
                application.resource.name,
                scale.value(application.resource.cpu_percent, cpus),
                format_cpu_time(application.resource.cpu_time_seconds)
            );
            let contributors: Vec<_> = application
                .processes
                .iter()
                .filter(|process| include_idle_windows || process.cpu_percent > 0.0)
                .collect();
            for (process_index, process) in contributors.iter().enumerate() {
                let child = if process_index + 1 == contributors.len() {
                    "`-"
                } else {
                    "|-"
                };
                let pid = process
                    .pid
                    .map_or_else(|| "-".to_string(), |pid| pid.to_string());
                let _ = writeln!(
                    out,
                    "   {child} {:<7} {:<27} {:>7.2}% {:>10}  pid {pid}",
                    "process",
                    process.name,
                    scale.value(process.cpu_percent, cpus),
                    format_cpu_time(process.cpu_time_seconds)
                );
            }
        }
        out.push('\n');
    }
    for group in &tree.groups {
        let unresolved = if group.mapping_status == MappingStatus::Unresolved {
            " [session mapping unresolved]"
        } else {
            ""
        };
        let _ = writeln!(
            out,
            "{:<42} {:>7.2}%{}",
            group.name,
            scale.value(group.cpu_percent, cpus),
            unresolved
        );
        for child in &group.children {
            let _ = writeln!(
                out,
                "|- {:<10} {:<27} {:>7.2}%",
                child.kind.as_str(),
                display_name(child),
                scale.value(child.cpu_percent, cpus)
            );
            if matches!(
                child.environment,
                EnvironmentKind::Docker | EnvironmentKind::WslContainer
            ) {
                let container_groups = if child.environment == EnvironmentKind::Docker {
                    &tree.docker_groups
                } else {
                    &tree.wslc_groups
                };
                if let Some(docker) = container_groups
                    .iter()
                    .find(|docker| docker.container.id == child.id)
                {
                    for process in &docker.children {
                        let _ = writeln!(
                            out,
                            "|  |- {:<7} {:<24} {:>7.2}% {:>10}",
                            "process",
                            container_child_name(process),
                            scale.value(process.cpu_percent, cpus),
                            format_cpu_time(process.cpu_time_seconds)
                        );
                    }
                    let _ = writeln!(
                        out,
                        "|  `- {:<7} {:<24} {:>7.2}%",
                        "unattributed",
                        "",
                        scale.value(docker.unattributed_cpu_percent, cpus)
                    );
                }
            }
        }
        let _ = writeln!(
            out,
            "`- {:<10} {:<27} {:>7.2}%\n",
            "unattributed",
            "",
            scale.value(group.unattributed_cpu_percent, cpus)
        );
        if group.over_attributed_cpu_percent > 0.0 {
            let _ = writeln!(
                out,
                "   sampling skew (children exceed host by {:.2}%)\n",
                scale.value(group.over_attributed_cpu_percent, cpus)
            );
        }
    }
    if !tree.unmapped_children.is_empty() {
        out.push_str("Session mapping unresolved; resources remain ungrouped:\n");
        for child in &tree.unmapped_children {
            let _ = writeln!(
                out,
                "   {:<10} {:<27} {:>7.2}%",
                child.kind.as_str(),
                display_name(child),
                scale.value(child.cpu_percent, cpus)
            );
        }
    }
    let attached_docker_ids: std::collections::HashSet<_> = tree
        .groups
        .iter()
        .flat_map(|group| &group.children)
        .filter(|child| child.environment == EnvironmentKind::Docker)
        .map(|child| child.id.as_str())
        .collect();
    let independent: Vec<_> = tree
        .docker_groups
        .iter()
        .filter(|group| !attached_docker_ids.contains(group.container.id.as_str()))
        .collect();
    if !independent.is_empty() {
        out.push_str("Docker\n");
        for (index, docker) in independent.iter().enumerate() {
            let container_prefix = if index + 1 == independent.len() {
                "`-"
            } else {
                "|-"
            };
            let _ = writeln!(
                out,
                "{container_prefix} {:<10} {:<27} {:>7.2}%",
                "container",
                display_name(&docker.container),
                scale.value(docker.container.cpu_percent, cpus)
            );
            for process in &docker.children {
                let _ = writeln!(
                    out,
                    "   |- {:<7} {:<27} {:>7.2}% {:>10}",
                    "process",
                    container_child_name(process),
                    scale.value(process.cpu_percent, cpus),
                    format_cpu_time(process.cpu_time_seconds)
                );
            }
            let _ = writeln!(
                out,
                "   `- {:<7} {:<27} {:>7.2}%",
                "unattributed",
                "",
                scale.value(docker.unattributed_cpu_percent, cpus)
            );
            if docker.over_attributed_cpu_percent > 0.0 {
                let _ = writeln!(
                    out,
                    "      sampling skew (processes exceed container by {:.2}%)",
                    scale.value(docker.over_attributed_cpu_percent, cpus)
                );
            }
        }
    }
    out
}

fn container_child_name(row: &ResourceUsage) -> std::borrow::Cow<'_, str> {
    if row.container_id.is_some() {
        return display_name(row).into();
    }
    row.name.as_str().into()
}

fn display_name(row: &ResourceUsage) -> String {
    row.source.as_ref().map_or_else(
        || row.name.clone(),
        |source| {
            let source = if matches!(
                row.environment,
                EnvironmentKind::Docker | EnvironmentKind::WslContainer
            ) && !(row.kind == crate::model::ResourceKind::Container
                && crate::buildkit::executor_id(&row.id).is_some())
                && source != "wsl"
                && !source.starts_with("wsl:")
            {
                crate::buildkit::executor_id(source)
                    .unwrap_or(source)
                    .chars()
                    .take(12)
                    .collect::<String>()
            } else {
                source.clone()
            };
            format!("[{source}] {}", row.name)
        },
    )
}
fn display_id(row: &ResourceUsage, tree: &AttributionTree) -> String {
    if row.kind == crate::model::ResourceKind::Application {
        return tree
            .windows_applications
            .iter()
            .find(|application| application.resource.id == row.id)
            .map(|application| {
                let count = application.processes.len();
                if count == 1 {
                    application.processes[0]
                        .pid
                        .map_or_else(|| "1 PID".to_string(), |pid| pid.to_string())
                } else {
                    format!("{count} PIDs")
                }
            })
            .unwrap_or_else(|| "-".to_string());
    }
    row.pid.map_or_else(
        || {
            crate::buildkit::executor_id(&row.id)
                .unwrap_or(&row.id)
                .chars()
                .take(12)
                .collect()
        },
        |pid| pid.to_string(),
    )
}
fn env_name(environment: EnvironmentKind) -> &'static str {
    match environment {
        EnvironmentKind::Windows => "Windows",
        EnvironmentKind::Wsl => "WSL",
        EnvironmentKind::WslContainer => "WSLC",
        EnvironmentKind::Docker => "Docker",
    }
}
pub(crate) fn format_bytes(bytes: u64) -> String {
    let value = bytes as f64;
    if value >= 1024.0 * 1024.0 * 1024.0 {
        format!("{:.2}G", value / (1024.0 * 1024.0 * 1024.0))
    } else if value >= 1024.0 * 1024.0 {
        format!("{:.0}M", value / (1024.0 * 1024.0))
    } else if value >= 1024.0 {
        format!("{:.0}K", value / 1024.0)
    } else {
        format!("{bytes}B")
    }
}

fn format_cpu_time(seconds: Option<f64>) -> String {
    let Some(seconds) = seconds.filter(|value| value.is_finite() && *value >= 0.0) else {
        return "-".to_string();
    };
    let hundredths = (seconds * 100.0).round() as u64;
    let minutes = hundredths / 6_000;
    let seconds = (hundredths % 6_000) / 100;
    let fraction = hundredths % 100;
    format!("{minutes}:{seconds:02}.{fraction:02}")
}

#[cfg(test)]
mod tests {
    use super::{display_name, flat, format_cpu_time, tree, CpuScale};
    use crate::attribution::{AttributionTree, DockerAttributionGroup};
    use crate::model::{EnvironmentKind, ResourceKind, ResourceUsage, WindowsApplicationUsage};
    use crate::monitor::MonitorSnapshot;

    #[test]
    fn shortens_docker_container_source_in_text_output() {
        let row = ResourceUsage {
            environment: EnvironmentKind::Docker,
            source: Some(
                "68dae66282ff3087c9e2ad1e0ab1f59ef121080203c1fd0128363d7706df28a2".to_string(),
            ),
            kind: ResourceKind::Process,
            id: "container:33390".to_string(),
            pid: Some(33390),
            start_id: None,
            docker_container_ids: Vec::new(),
            container_id: None,
            ppid: Some(1),
            name: "simx".to_string(),
            args: Some("simx".to_string()),
            cpu_percent: 8.06,
            cpu_time_seconds: None,
            memory_bytes: 25 * 1024 * 1024,
        };

        assert_eq!(display_name(&row), "[68dae66282ff] simx");
        assert_eq!(row.source.as_deref().unwrap().len(), 64);
    }

    #[test]
    fn formats_top_style_cumulative_cpu_time() {
        assert_eq!(format_cpu_time(None), "-");
        assert_eq!(format_cpu_time(Some(0.0)), "0:00.00");
        assert_eq!(format_cpu_time(Some(3_723.456)), "62:03.46");
    }

    #[test]
    fn flat_columns_follow_top_style_process_order() {
        let row = ResourceUsage {
            environment: EnvironmentKind::Wsl,
            source: None,
            kind: ResourceKind::Process,
            id: "42".into(),
            pid: Some(42),
            start_id: None,
            docker_container_ids: Vec::new(),
            container_id: None,
            ppid: None,
            name: "worker".into(),
            args: None,
            cpu_percent: 1.0,
            cpu_time_seconds: Some(2.0),
            memory_bytes: 3,
        };
        let output = flat(&snapshot(row), CpuScale::Host);
        let header = output.lines().nth(1).unwrap();
        let positions: Vec<_> = ["ID/PID", "CPU%", "MEM", "TIME+", "COMMAND"]
            .iter()
            .map(|column| header.find(column).unwrap())
            .collect();
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
    }

    fn snapshot(row: ResourceUsage) -> MonitorSnapshot {
        MonitorSnapshot {
            action_scope: None,
            cpu_overlap_unresolved: false,
            host_memory: None,
            host_history: Default::default(),
            environment_summary: Default::default(),
            host_cpu_percent: None,
            cpu_breakdown: None,
            sort: Default::default(),
            query_source: None,
            host_logical_cpu_count: 16,
            resources: vec![row.clone()],
            pid_resources: vec![row.clone()],
            tree: AttributionTree {
                host_logical_cpu_count: 16,
                groups: Vec::new(),
                unmapped_children: Vec::new(),
                docker_groups: vec![DockerAttributionGroup {
                    container: row,
                    children: Vec::new(),
                    unattributed_cpu_percent: 0.0,
                    over_attributed_cpu_percent: 0.0,
                }],
                wslc_groups: Vec::new(),
                windows_applications: Vec::new(),
            },
            warnings: Vec::new(),
        }
    }

    #[test]
    fn memory_and_name_tree_views_include_idle_windows_processes() {
        let mut process = crate::query::tests::row("idle-worker", 0.0, 4096);
        process.environment = EnvironmentKind::Windows;
        let mut app = process.clone();
        app.kind = crate::model::ResourceKind::Application;
        app.name = "idle-app".into();
        let mut snapshot = snapshot(app.clone());
        snapshot.tree.docker_groups.clear();
        snapshot
            .tree
            .windows_applications
            .push(crate::model::WindowsApplicationUsage {
                resource: app,
                processes: vec![process],
            });
        assert!(!super::tree(&snapshot, CpuScale::Host).contains("idle-app"));
        for key in [crate::query::SortKey::Memory, crate::query::SortKey::Name] {
            snapshot.sort.key = key;
            let output = super::tree(&snapshot, CpuScale::Host);
            assert!(output.contains("idle-app"));
            assert!(output.contains("idle-worker"));
        }
    }

    #[test]
    fn renders_flat_and_tree_in_the_selected_cpu_scale() {
        let row = ResourceUsage {
            environment: EnvironmentKind::Docker,
            source: None,
            kind: ResourceKind::Container,
            id: "container".into(),
            pid: None,
            start_id: None,
            docker_container_ids: Vec::new(),
            container_id: None,
            ppid: None,
            name: "work".into(),
            args: None,
            cpu_percent: 6.25,
            cpu_time_seconds: None,
            memory_bytes: 0,
        };
        let snapshot = snapshot(row);

        let core_flat = flat(&snapshot, CpuScale::Core);
        let core_tree = tree(&snapshot, CpuScale::Core);
        assert!(core_flat.contains("1 core = 100%"));
        assert!(core_flat.contains("100.00%"));
        assert!(core_tree.contains("100.00%"));

        let host_flat = flat(&snapshot, CpuScale::Host);
        let host_tree = tree(&snapshot, CpuScale::Host);
        assert!(host_flat.contains("whole host = 100%"));
        assert!(host_flat.contains("  6.25%"));
        assert!(host_tree.contains("  6.25%"));
    }

    #[test]
    fn flat_application_and_other_rows_share_cpu_column_alignment() {
        let application = ResourceUsage {
            environment: EnvironmentKind::Windows,
            source: None,
            kind: ResourceKind::Application,
            id: "windows-app:test".into(),
            pid: None,
            start_id: None,
            docker_container_ids: Vec::new(),
            container_id: None,
            ppid: None,
            name: "Test".into(),
            args: None,
            cpu_percent: 6.25,
            cpu_time_seconds: None,
            memory_bytes: 1,
        };
        let mut container = application.clone();
        container.environment = EnvironmentKind::Docker;
        container.kind = ResourceKind::Container;
        container.id = "container".into();
        let mut snapshot = snapshot(container.clone());
        snapshot.resources = vec![application.clone(), container];
        snapshot.tree.windows_applications = vec![WindowsApplicationUsage {
            resource: application.clone(),
            processes: vec![application.clone(), application.clone(), application],
        }];

        let output = flat(&snapshot, CpuScale::Host);
        let rows: Vec<_> = output
            .lines()
            .filter(|line| line.starts_with("Windows") || line.starts_with("Docker"))
            .collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].find("  6.25%"), rows[1].find("  6.25%"));
        assert!(rows[0].contains("3 PIDs"));
        assert!(!rows[0].contains("(3 PIDs)"));
    }

    #[test]
    fn flat_application_uses_singular_pid_count() {
        let application = ResourceUsage {
            environment: EnvironmentKind::Windows,
            source: None,
            kind: ResourceKind::Application,
            id: "windows-app:test".into(),
            pid: None,
            start_id: None,
            docker_container_ids: Vec::new(),
            container_id: None,
            ppid: None,
            name: "Test".into(),
            args: None,
            cpu_percent: 1.0,
            cpu_time_seconds: Some(2.0),
            memory_bytes: 3,
        };
        let mut process = application.clone();
        process.kind = crate::model::ResourceKind::Process;
        process.pid = Some(42);
        let mut snapshot = snapshot(application.clone());
        snapshot.resources = vec![application.clone()];
        snapshot.tree.windows_applications = vec![WindowsApplicationUsage {
            resource: application,
            processes: vec![process],
        }];

        let output = flat(&snapshot, CpuScale::Host);
        assert!(output.contains("          42"));
        assert!(!output.contains("1 PID"));
    }

    #[test]
    fn flat_application_falls_back_when_single_pid_is_unknown() {
        let application = ResourceUsage {
            environment: EnvironmentKind::Windows,
            source: None,
            kind: ResourceKind::Application,
            id: "windows-app:test".into(),
            pid: None,
            start_id: None,
            docker_container_ids: Vec::new(),
            container_id: None,
            ppid: None,
            name: "Test".into(),
            args: None,
            cpu_percent: 1.0,
            cpu_time_seconds: Some(2.0),
            memory_bytes: 3,
        };
        let process = application.clone();
        let mut snapshot = snapshot(application.clone());
        snapshot.resources = vec![application.clone()];
        snapshot.tree.windows_applications = vec![WindowsApplicationUsage {
            resource: application,
            processes: vec![process],
        }];

        let output = flat(&snapshot, CpuScale::Host);
        assert!(output.contains("1 PID"));
        assert!(!output.contains("(1 PID)"));
    }

    #[test]
    fn tree_nests_windows_processes_under_the_application_total() {
        let mut process = ResourceUsage {
            environment: EnvironmentKind::Windows,
            source: None,
            kind: ResourceKind::Process,
            id: "42".into(),
            pid: Some(42),
            start_id: Some(42),
            docker_container_ids: Vec::new(),
            container_id: None,
            ppid: None,
            name: "msedgewebview2".into(),
            args: None,
            cpu_percent: 2.0,
            cpu_time_seconds: None,
            memory_bytes: 1,
        };
        let mut application = process.clone();
        application.kind = ResourceKind::Application;
        application.id = "windows-app:ms-teams".into();
        application.pid = None;
        application.name = "Teams".into();
        let mut snapshot = snapshot(application.clone());
        snapshot.tree.windows_applications = vec![WindowsApplicationUsage {
            resource: application,
            processes: vec![process.clone()],
        }];

        let output = tree(&snapshot, CpuScale::Host);
        assert!(output.contains("Windows applications"));
        assert!(output.contains("application Teams"));
        assert!(output.contains("msedgewebview2"));
        assert!(output.contains("pid 42"));

        process.cpu_percent = 99.0;
        assert_eq!(
            snapshot.tree.windows_applications[0].resource.cpu_percent,
            2.0
        );
    }

    #[test]
    fn tree_does_not_render_missing_process_pid_as_zero() {
        let process = ResourceUsage {
            environment: EnvironmentKind::Windows,
            source: None,
            kind: ResourceKind::Process,
            id: "unknown".into(),
            pid: None,
            start_id: None,
            docker_container_ids: Vec::new(),
            container_id: None,
            ppid: None,
            name: "worker".into(),
            args: None,
            cpu_percent: 1.0,
            cpu_time_seconds: None,
            memory_bytes: 1,
        };
        let mut application = process.clone();
        application.kind = ResourceKind::Application;
        application.name = "Test".into();
        let mut snapshot = snapshot(application.clone());
        snapshot.tree.windows_applications = vec![WindowsApplicationUsage {
            resource: application,
            processes: vec![process.clone()],
        }];

        let output = tree(&snapshot, CpuScale::Host);
        assert!(output.contains("pid -"));
        assert!(!output.contains("pid 0"));
    }

    #[test]
    fn tree_hides_zero_cpu_windows_applications_without_hiding_json_model() {
        let mut application = ResourceUsage {
            environment: EnvironmentKind::Windows,
            source: None,
            kind: ResourceKind::Application,
            id: "windows-app:idle".into(),
            pid: None,
            start_id: None,
            docker_container_ids: Vec::new(),
            container_id: None,
            ppid: None,
            name: "IdleApp".into(),
            args: None,
            cpu_percent: 0.0,
            cpu_time_seconds: None,
            memory_bytes: 1,
        };
        let mut snapshot = snapshot(application.clone());
        snapshot.tree.windows_applications = vec![WindowsApplicationUsage {
            resource: application.clone(),
            processes: Vec::new(),
        }];

        assert!(!tree(&snapshot, CpuScale::Host).contains("Windows applications"));
        assert_eq!(snapshot.tree.windows_applications.len(), 1);

        application.cpu_percent = 1.0;
        snapshot.tree.windows_applications[0].resource = application;
        assert!(tree(&snapshot, CpuScale::Host).contains("IdleApp"));
    }
}
