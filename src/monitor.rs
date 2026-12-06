use crate::attribution::{self, AttributionTree};
use crate::collector::CollectorPlan;
use crate::model::{ResourceKind, ResourceUsage, WindowsApplicationUsage};
use crate::query::{QuerySource, ResourceQuery, Sort};
use crate::{docker, sampler, windows, windows_app, wslc};
use std::error::Error;
use std::thread;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct MonitorConfig {
    pub sort: Sort,
    pub interval: Duration,
    pub limit: usize,
    pub show_wsl_host: bool,
    pub wsl_only: bool,
    pub no_wslc: bool,
    pub no_docker: bool,
    pub hide_infra: bool,
    pub hide_windows: bool,
    pub show_container_processes: bool,
    pub container_process_limit: usize,
    pub collect_windows_applications: bool,
}

pub struct Monitor {
    config: MonitorConfig,
    distro: Option<String>,
}

pub struct MonitorSnapshot {
    pub action_scope: Option<crate::action::Scope>,
    pub cpu_overlap_unresolved: bool,
    pub host_cpu_percent: Option<f64>,
    pub cpu_breakdown: Option<crate::cpu_accounting::Breakdown>,
    pub host_memory: Option<crate::model::HostMemory>,
    pub host_history: crate::history::HostHistory,
    pub environment_summary: crate::summary::EnvironmentSummary,
    pub sort: Sort,
    pub query_source: Option<QuerySource>,
    pub host_logical_cpu_count: u32,
    pub resources: Vec<ResourceUsage>,
    pub pid_resources: Vec<ResourceUsage>,
    pub tree: AttributionTree,
    pub warnings: Vec<String>,
}

impl MonitorConfig {
    pub fn query(&self) -> ResourceQuery {
        ResourceQuery {
            sort: self.sort,
            limit: self.limit,
            container_process_limit: self.container_process_limit,
            show_container_processes: self.show_container_processes,
            show_wsl_host: self.show_wsl_host,
            hide_infra: self.hide_infra,
            hide_windows: self.hide_windows,
        }
    }
}

impl MonitorSnapshot {
    pub fn requery(&mut self, query: &ResourceQuery) {
        if let Some(source) = &self.query_source {
            self.sort = query.sort;
            self.resources = query.flat(&source.resources);
            self.pid_resources = query.flat(&source.pid_resources);
            self.tree = query.tree(&source.tree);
        }
    }

    pub(crate) fn from_collected(
        pid_resources: Vec<ResourceUsage>,
        tree: AttributionTree,
        warnings: Vec<String>,
        config: &MonitorConfig,
    ) -> Self {
        let mut resources = pid_resources.clone();
        apply_windows_application_view(&mut resources, &tree.windows_applications, config);
        let query = config.query();
        Self {
            action_scope: None,
            host_cpu_percent: None,
            cpu_overlap_unresolved: false,
            cpu_breakdown: None,
            host_memory: None,
            host_history: Default::default(),
            environment_summary: Default::default(),
            sort: config.sort,
            host_logical_cpu_count: tree.host_logical_cpu_count,
            resources: query.flat(&resources),
            pid_resources: query.flat(&pid_resources),
            tree: query.tree(&tree),
            warnings,
            query_source: Some(QuerySource {
                resources,
                pid_resources,
                tree,
            }),
        }
    }
}

impl Monitor {
    pub fn new(config: MonitorConfig, distro: Option<String>) -> Self {
        Self { config, distro }
    }
    pub fn sample(&mut self) -> Result<MonitorSnapshot, Box<dyn Error>> {
        let mut warnings = Vec::new();
        let mut collector_plan =
            CollectorPlan::native(self.distro.as_deref(), self.config.wsl_only)?;
        let mut linux_before = collector_plan.capture()?;
        if self.config.no_docker {
            normalize_disabled_buildkit(&mut linux_before);
        }
        let linux_before_complete = linux_before.warnings.is_empty();
        for warning in linux_before.warnings {
            push_unique_warning(&mut warnings, warning);
        }
        let windows_before = if self.config.wsl_only {
            None
        } else {
            Some(windows::snapshot()?)
        };
        let collector_cpu_count = match windows_before.as_ref() {
            Some(snapshot) => snapshot.host_logical_cpu_count,
            None => wsl_only_host_cpu_count()?,
        };
        let collect_wslc = !self.config.wsl_only && !self.config.no_wslc;
        let collect_docker = !self.config.no_docker;
        let interval = self.config.interval.max(Duration::from_secs(2));
        let wslc_worker = collect_wslc.then(|| {
            thread::spawn(move || {
                let baseline =
                    wslc::aggregate_usage(collector_cpu_count).map_err(|e| e.to_string())?;
                if !baseline.resources.is_empty() {
                    thread::sleep(interval);
                }
                let (mut usage, complete) =
                    wslc::usage(collector_cpu_count).map_err(|e| e.to_string())?;
                let mut probes = baseline.cpu_probes;
                probes.append(&mut usage.cpu_probes);
                usage.cpu_probes = probes;
                Ok::<_, String>((usage, complete))
            })
        });
        let docker_worker = collect_docker.then(|| {
            thread::spawn(move || {
                let baseline =
                    docker::aggregate_usage(collector_cpu_count).map_err(|e| e.to_string())?;
                if !baseline.resources.is_empty() {
                    thread::sleep(interval);
                }
                let (mut usage, complete) =
                    docker::usage(collector_cpu_count).map_err(|e| e.to_string())?;
                let mut probes = baseline.cpu_probes;
                probes.append(&mut usage.cpu_probes);
                usage.cpu_probes = probes;
                Ok::<_, String>((usage, complete))
            })
        });
        thread::sleep(self.config.interval);
        let mut linux_middle = collector_plan.capture();
        if self.config.no_docker {
            if let Ok(snapshots) = &mut linux_middle {
                normalize_disabled_buildkit(snapshots);
            }
        }
        let mut wslc_result = wslc_worker.map(|worker| {
            worker
                .join()
                .unwrap_or_else(|_| Err("WSLC collector panicked".to_string()))
        });
        let mut docker_result = docker_worker.map(|worker| {
            worker
                .join()
                .unwrap_or_else(|_| Err("Docker collector panicked".to_string()))
        });
        // Bracket both container probe rounds with the primary kernel samples.
        let mut linux_after = collector_plan.capture()?;
        if self.config.no_docker {
            normalize_disabled_buildkit(&mut linux_after);
        }
        let windows_after = if self.config.wsl_only {
            None
        } else {
            let after = windows::snapshot()?;
            Some(if let Some(before) = &windows_before {
                windows::retry_initial_cpu_sample(before, after, windows::snapshot)
            } else {
                after
            })
        };
        let linux_middle_complete = match &linux_middle {
            Ok(middle) => {
                for warning in &middle.warnings {
                    push_unique_warning(&mut warnings, warning.clone());
                }
                middle.warnings.is_empty()
                    && same_additional_sources(&linux_before.additional, &middle.additional)
                    && same_additional_sources(&middle.additional, &linux_after.additional)
            }
            Err(error) => {
                push_unique_warning(
                    &mut warnings,
                    format!("additional WSL sampling unavailable: {error}"),
                );
                false
            }
        };
        let linux_complete = linux_before_complete
            && linux_middle_complete
            && linux_after.warnings.is_empty()
            && same_additional_sources(&linux_before.additional, &linux_after.additional);
        for warning in linux_after.warnings {
            push_unique_warning(&mut warnings, warning);
        }
        let host_cpu_count = windows_after
            .as_ref()
            .map_or(collector_cpu_count, |snapshot| {
                snapshot.host_logical_cpu_count
            });
        if self.config.wsl_only {
            warnings.push(wsl_only_warning().to_string());
        }

        let mut linux_usage =
            sampler::calculate_usage(&linux_before.primary, &linux_after.primary, host_cpu_count);
        for (name, before) in &linux_before.additional {
            if let Some((_, after)) = linux_after
                .additional
                .iter()
                .find(|(candidate, _)| candidate.eq_ignore_ascii_case(name))
            {
                linux_usage.extend(sampler::calculate_usage(before, after, host_cpu_count));
            }
        }
        let mut windows_usage = Vec::new();
        if let (Some(before), Some(after)) = (&windows_before, &windows_after) {
            if before.host_logical_cpu_count != after.host_logical_cpu_count {
                warnings.push(format!(
                    "Windows logical CPU count changed ({} -> {})",
                    before.host_logical_cpu_count, after.host_logical_cpu_count
                ));
            }
            windows_usage = windows::calculate_usage(before, after);
        }
        if collector_cpu_count != host_cpu_count {
            warnings.push(format!(
                "container collector results discarded because the Windows logical CPU count changed during sampling ({collector_cpu_count} -> {host_cpu_count})"
            ));
            wslc_result = None;
            docker_result = None;
        }
        // Each enabled source must be complete, even when it has no rows.
        let mut summary_available = [
            windows_before.is_some()
                && windows_after.is_some()
                && collector_cpu_count == host_cpu_count,
            linux_complete && collector_cpu_count == host_cpu_count,
            matches!(wslc_result.as_ref(), Some(Ok((_, true)))),
            false, // Docker also depends on the WSL BuildKit observations below.
        ];
        let mut guest_cpu = crate::guest_cpu::History::default();
        guest_cpu.kernel(linux_before.primary.system_cpu.as_ref());
        if let Ok(middle) = &linux_middle {
            guest_cpu.kernel(middle.primary.system_cpu.as_ref());
        }
        guest_cpu.kernel(linux_after.primary.system_cpu.as_ref());
        if let Some(Ok((usage, _))) = &wslc_result {
            guest_cpu.containers(2, &usage.cpu_probes);
        }
        if let Some(Ok((usage, _))) = &docker_result {
            guest_cpu.containers(3, &usage.cpu_probes);
        }
        let wslc_ready = !collect_wslc || wslc_result.as_ref().is_some_and(Result::is_ok);
        let wslc_usage = match wslc_result {
            None => wslc::WslcUsage::default(),
            Some(result) => match result {
                Ok((result, _)) => {
                    warnings.extend(result.warnings.iter().cloned());
                    result
                }
                Err(error) => {
                    warnings.push(format!("WSLC collector unavailable: {error}"));
                    wslc::WslcUsage::default()
                }
            },
        };
        let (docker_usage, docker_complete) = merge_docker_usage(
            &mut linux_usage,
            docker_result,
            collect_docker,
            summary_available[1],
            &mut warnings,
        );
        summary_available[3] = docker_complete;
        let containers_ready = wslc_ready
            && (!collect_docker || docker_complete)
            && collector_cpu_count == host_cpu_count;
        // Process sums are not common-window cgroup counters. Include builds
        // as targets so overlap resolution cannot silently erase their CPU.
        let guest_targets: Vec<_> = wslc_usage
            .resources
            .iter()
            .map(|r| (2, r.id.clone()))
            .chain(docker_usage.iter().map(|r| (3, r.resource.id.clone())))
            .collect();
        let hosts: Vec<_> = windows_usage
            .iter()
            .filter(|row| attribution::is_host_resource(row))
            .cloned()
            .collect();
        let applications = if should_collect_windows_metadata(&self.config, &windows_usage) {
            windows::application_metadata()
                .map(|metadata| windows_app::group_processes(&windows_usage, &metadata))
                .unwrap_or_else(|error| {
                    warnings.push(format!("Windows application metadata unavailable: {error}"));
                    windows_app::group_processes(&windows_usage, &Default::default())
                })
        } else {
            Vec::new()
        };
        let mut tree = attribution::build_tree_with_docker(
            host_cpu_count,
            &hosts,
            &linux_usage,
            &wslc_usage.resources,
            &docker_usage,
        );
        attribution::attach_wslc_processes(&mut tree, &wslc_usage.process_resources);
        tree.windows_applications = applications;
        let mut resources = linux_usage;
        resources.extend(windows_usage);
        resources.extend(wslc_usage.resources);
        if self.config.show_container_processes {
            resources.extend(
                wslc_usage
                    .process_resources
                    .iter()
                    .flat_map(|item| item.processes.iter().cloned()),
            );
            resources.extend(
                docker_usage
                    .iter()
                    .flat_map(|item| item.processes.iter().cloned()),
            );
        }
        resources.extend(docker_usage.into_iter().map(|item| item.resource));
        let mut snapshot = MonitorSnapshot::from_collected(resources, tree, warnings, &self.config);
        snapshot.environment_summary = guest_cpu.summarize(
            &snapshot
                .query_source
                .as_ref()
                .expect("collected snapshot retains query source")
                .pid_resources,
            summary_available,
            self.config.interval,
            &mut snapshot.warnings,
        );
        snapshot.host_memory = windows_after.as_ref().and_then(|sample| sample.host_memory);
        snapshot.environment_summary.set_wsl_cpu(
            (collector_cpu_count == host_cpu_count)
                .then(|| {
                    crate::linux_cpu::usage(
                        &linux_before.primary,
                        &linux_after.primary,
                        host_cpu_count,
                    )
                })
                .flatten(),
        );
        snapshot.cpu_breakdown = windows_after
            .as_ref()
            .zip(windows_before.as_ref())
            .and_then(|(after, before)| windows::cpu_breakdown(before, after));
        snapshot.host_cpu_percent = snapshot.cpu_breakdown.map(|cpu| cpu.total);
        if !self.config.wsl_only && snapshot.cpu_breakdown.is_none() {
            snapshot
                .warnings
                .push("Host CPU partition counters unavailable or inconsistent; CPU is N/A".into());
        }
        crate::guest_cpu::apply(
            &mut snapshot,
            &guest_cpu,
            &guest_targets
                .iter()
                .map(|(env, id)| (*env, id.as_str()))
                .collect::<Vec<_>>(),
            containers_ready,
            self.config.interval,
        );
        Ok(snapshot)
    }
}

/// Keep useful rows from either source, but only publish a Docker total once
/// both CLI stats and the WSL process samples (including BuildKit) are complete.
fn merge_docker_usage(
    linux: &mut Vec<ResourceUsage>,
    result: Option<Result<(docker::DockerUsage, bool), String>>,
    enabled: bool,
    linux_complete: bool,
    warnings: &mut Vec<String>,
) -> (Vec<crate::model::ContainerProcessUsage>, bool) {
    let (mut containers, cli_complete) = match result {
        Some(Ok((usage, complete))) => {
            warnings.extend(usage.warnings);
            (usage.resources, complete)
        }
        Some(Err(error)) => {
            warnings.push(format!("Docker collector unavailable: {error}"));
            (Vec::new(), false)
        }
        None => (Vec::new(), false),
    };
    if enabled && cli_complete {
        docker::attach_wsl_processes(linux, &mut containers);
    }
    containers.extend(crate::buildkit::take_usage(linux, enabled));
    (containers, enabled && cli_complete && linux_complete)
}

#[cfg(target_os = "windows")]
fn wsl_only_host_cpu_count() -> Result<u32, Box<dyn Error>> {
    windows::host_logical_cpu_count()
}

#[cfg(not(target_os = "windows"))]
fn wsl_only_host_cpu_count() -> Result<u32, Box<dyn Error>> {
    Ok(std::thread::available_parallelism().map_or(1, |count| count.get() as u32))
}

#[cfg(target_os = "windows")]
fn wsl_only_warning() -> &'static str {
    "--wsl-only uses the Windows logical CPU count but disables Windows host attribution"
}

#[cfg(not(target_os = "windows"))]
fn wsl_only_warning() -> &'static str {
    "--wsl-only uses the WSL-visible logical CPU count; exact host normalization and Windows host attribution require Windows interop"
}

fn should_collect_windows_metadata(
    config: &MonitorConfig,
    windows_usage: &[ResourceUsage],
) -> bool {
    config.collect_windows_applications
        && !config.wsl_only
        && windows_usage.iter().any(|row| {
            row.environment == crate::model::EnvironmentKind::Windows
                && row.kind == ResourceKind::Process
        })
}

fn apply_windows_application_view(
    resources: &mut Vec<ResourceUsage>,
    applications: &[WindowsApplicationUsage],
    config: &MonitorConfig,
) {
    if !config.collect_windows_applications || config.wsl_only {
        return;
    }
    resources.retain(|row| {
        row.environment != crate::model::EnvironmentKind::Windows
            || row.kind != ResourceKind::Process
    });
    resources.extend(
        applications
            .iter()
            .map(|application| application.resource.clone()),
    );
}

fn push_unique_warning(warnings: &mut Vec<String>, warning: String) {
    if !warnings.contains(&warning) {
        warnings.push(warning);
    }
}

fn normalize_disabled_buildkit(snapshots: &mut crate::collector::CollectedSnapshots) {
    crate::buildkit::normalize_disabled_snapshot(&mut snapshots.primary);
    for (_, snapshot) in &mut snapshots.additional {
        crate::buildkit::normalize_disabled_snapshot(snapshot);
    }
}

fn same_additional_sources(
    left: &[(String, crate::model::Snapshot)],
    right: &[(String, crate::model::Snapshot)],
) -> bool {
    left.len() == right.len()
        && left.iter().all(|(name, _)| {
            right
                .iter()
                .any(|(other, _)| name.eq_ignore_ascii_case(other))
        })
}

#[cfg(test)]
mod tests {
    use super::{
        apply_windows_application_view, push_unique_warning, same_additional_sources,
        should_collect_windows_metadata, wsl_only_warning, MonitorConfig,
    };
    use crate::model::{EnvironmentKind, ResourceKind, ResourceUsage, WindowsApplicationUsage};
    use std::time::Duration;

    fn prepare_flat_resources(rows: &mut Vec<ResourceUsage>, config: &MonitorConfig) {
        *rows = config.query().flat(rows);
    }

    fn config() -> MonitorConfig {
        MonitorConfig {
            sort: Default::default(),
            interval: Duration::from_secs(1),
            limit: 30,
            show_wsl_host: false,
            wsl_only: false,
            no_wslc: false,
            no_docker: false,
            hide_infra: false,
            hide_windows: false,
            show_container_processes: false,
            container_process_limit: 5,
            collect_windows_applications: true,
        }
    }

    #[test]
    #[ignore = "requires live Windows/WSL and a running supported Docker container"]
    fn live_exclusive_guest_cpu() {
        let mut options = config();
        options.interval = Duration::from_secs(3);
        options.no_wslc = true;
        options.collect_windows_applications = false;
        let snapshot = super::Monitor::new(options, None).sample().unwrap();
        println!(
            "total={:?} environments={:?} unresolved={} warnings={:?}",
            snapshot.host_cpu_percent,
            snapshot.environment_summary.0,
            snapshot.cpu_overlap_unresolved,
            snapshot.warnings
        );
        assert!(snapshot.environment_summary.0[3].is_some());
        assert!(!snapshot.cpu_overlap_unresolved);
    }

    fn resource(environment: EnvironmentKind, kind: ResourceKind, name: &str) -> ResourceUsage {
        ResourceUsage {
            environment,
            source: None,
            kind,
            id: name.to_string(),
            pid: Some(1),
            start_id: None,
            docker_container_ids: Vec::new(),
            container_id: None,
            ppid: None,
            name: name.to_string(),
            args: None,
            cpu_percent: 1.0,
            cpu_time_seconds: None,
            memory_bytes: 0,
        }
    }

    #[test]
    fn docker_merge_preserves_observations_but_never_publishes_a_partial_total() {
        let mut build = resource(EnvironmentKind::Docker, ResourceKind::Process, "git");
        build.source = crate::buildkit::source("0::/docker/buildkit/job1", Some("docker-desktop"));
        build.cpu_percent = 6.25;
        build.memory_bytes = 4096;
        let mut ordinary = resource(EnvironmentKind::Docker, ResourceKind::Container, "web");
        ordinary.pid = None;
        let stats = docker_stats(vec![crate::model::ContainerProcessUsage {
            resource: ordinary,
            processes: Vec::new(),
            details_failed: false,
            host_pids: Vec::new(),
        }]);
        for (cli, linux_complete, expected_rows, expected_warning) in [
            (
                Some(Err("docker stats timed out".to_string())),
                true,
                1,
                true,
            ),
            (None, true, 1, false),
            (
                Some(Ok((crate::docker::DockerUsage::default(), false))),
                true,
                1,
                false,
            ),
            (Some(Ok((stats.clone(), true))), false, 2, false),
        ] {
            let mut linux = vec![build.clone()];
            let mut warnings = Vec::new();
            let (containers, complete) =
                super::merge_docker_usage(&mut linux, cli, true, linux_complete, &mut warnings);
            assert!(!complete);
            assert!(linux.is_empty());
            assert_eq!(containers.len(), expected_rows);
            assert_eq!(containers.last().unwrap().processes, [build.clone()]);
            assert_eq!(!warnings.is_empty(), expected_warning);
            let rows: Vec<_> = containers.into_iter().map(|r| r.resource).collect();
            assert!(crate::summary::EnvironmentSummary::collect(
                &rows,
                [false, false, false, complete]
            )
            .0[3]
                .is_none());
        }

        let (containers, complete) = super::merge_docker_usage(
            &mut vec![build],
            Some(Ok((stats, true))),
            true,
            true,
            &mut Vec::new(),
        );
        let rows: Vec<_> = containers.into_iter().map(|r| r.resource).collect();
        let summary =
            crate::summary::EnvironmentSummary::collect(&rows, [false, false, false, complete]);
        assert_eq!(summary.0[3].unwrap().cpu_percent, Some(7.25));
        assert_eq!(summary.0[3].unwrap().memory_bytes, Some(4096));
    }

    fn docker_stats(
        resources: Vec<crate::model::ContainerProcessUsage>,
    ) -> crate::docker::DockerUsage {
        crate::docker::DockerUsage {
            available: true,
            resources,
            ..Default::default()
        }
    }

    #[test]
    fn docker_merge_distinguishes_a_complete_empty_observation_from_disabled_collection() {
        let (rows, complete) = super::merge_docker_usage(
            &mut Vec::new(),
            Some(Ok((docker_stats(Vec::new()), true))),
            true,
            true,
            &mut Vec::new(),
        );
        assert!(rows.is_empty());
        assert!(complete);

        let mut process = resource(EnvironmentKind::Docker, ResourceKind::Process, "git");
        process.source = crate::buildkit::source("0::/docker/buildkit/job1", None);
        let mut linux = vec![process];
        let (rows, complete) =
            super::merge_docker_usage(&mut linux, None, false, true, &mut Vec::new());
        assert!(rows.is_empty());
        assert!(!complete);
        assert_eq!(linux[0].environment, EnvironmentKind::Wsl);
        assert!(linux[0].source.is_none());
    }

    #[test]
    fn docker_collection_completeness_requires_paired_additional_sources() {
        let snapshot = || crate::model::Snapshot {
            system_cpu: None,
            captured_at: std::time::Instant::now(),
            processes: Vec::new(),
        };
        let before = Vec::new();
        let after = vec![("docker-desktop".to_string(), snapshot())];
        assert!(!same_additional_sources(&before, &after));
        assert!(same_additional_sources(
            &after,
            &[("DOCKER-DESKTOP".to_string(), snapshot())]
        ));
    }

    #[test]
    fn wsl_only_skips_windows_metadata_collection() {
        let mut config = config();
        config.wsl_only = true;
        let windows = vec![resource(
            EnvironmentKind::Windows,
            ResourceKind::Process,
            "Teams",
        )];
        assert!(!should_collect_windows_metadata(&config, &windows));
    }

    #[test]
    fn wsl_only_warning_matches_the_native_platform() {
        #[cfg(target_os = "windows")]
        assert_eq!(
            wsl_only_warning(),
            "--wsl-only uses the Windows logical CPU count but disables Windows host attribution"
        );

        #[cfg(not(target_os = "windows"))]
        assert_eq!(
            wsl_only_warning(),
            "--wsl-only uses the WSL-visible logical CPU count; exact host normalization and Windows host attribution require Windows interop"
        );
    }

    #[test]
    fn pid_only_output_skips_windows_metadata_collection() {
        let mut config = config();
        config.collect_windows_applications = false;
        let windows = vec![resource(
            EnvironmentKind::Windows,
            ResourceKind::Process,
            "Teams",
        )];
        assert!(!should_collect_windows_metadata(&config, &windows));
    }

    #[test]
    fn pid_only_output_preserves_windows_process_rows() {
        let mut config = config();
        config.collect_windows_applications = false;
        let process = resource(EnvironmentKind::Windows, ResourceKind::Process, "chrome");
        let mut application = process.clone();
        application.kind = ResourceKind::Application;
        let applications = vec![WindowsApplicationUsage {
            resource: application,
            processes: vec![process.clone()],
        }];
        let mut resources = vec![process];

        apply_windows_application_view(&mut resources, &applications, &config);

        assert_eq!(resources.len(), 1);
        assert_eq!(resources[0].kind, ResourceKind::Process);
    }

    #[test]
    fn host_only_windows_rows_skip_metadata_collection() {
        let windows = vec![resource(
            EnvironmentKind::Windows,
            ResourceKind::Host,
            "vmmemwsl",
        )];
        assert!(!should_collect_windows_metadata(&config(), &windows));
    }

    #[test]
    fn flat_output_hides_hosts_but_preserves_resource_kinds() {
        let mut rows = vec![
            resource(EnvironmentKind::Windows, ResourceKind::Host, "vmmemwsl"),
            resource(EnvironmentKind::Wsl, ResourceKind::Infra, "plan9"),
            resource(
                EnvironmentKind::WslContainer,
                ResourceKind::Container,
                "container",
            ),
        ];
        prepare_flat_resources(&mut rows, &config());
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().any(|row| row.kind == ResourceKind::Infra));
        assert!(rows.iter().any(|row| row.kind == ResourceKind::Container));
    }

    #[test]
    fn duplicate_collector_warnings_are_reported_once() {
        let mut warnings = Vec::new();
        push_unique_warning(&mut warnings, "same failure".into());
        push_unique_warning(&mut warnings, "same failure".into());
        assert_eq!(warnings, ["same failure"]);
    }

    #[test]
    fn flat_output_options_show_hosts_hide_infra_and_apply_limit() {
        let mut options = config();
        options.show_wsl_host = true;
        options.hide_infra = true;
        options.limit = 1;
        let mut rows = vec![
            resource(EnvironmentKind::Windows, ResourceKind::Host, "vmmemwsl"),
            resource(EnvironmentKind::Wsl, ResourceKind::Infra, "plan9"),
        ];
        prepare_flat_resources(&mut rows, &options);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].kind, ResourceKind::Host);
    }

    #[test]
    fn flat_limit_ranks_container_and_keeps_its_process_children_together() {
        let mut options = config();
        options.show_container_processes = true;
        options.limit = 1;
        let mut container = resource(
            EnvironmentKind::Docker,
            ResourceKind::Container,
            "container-id",
        );
        container.cpu_percent = 10.0;
        container.pid = None;
        let mut process = resource(EnvironmentKind::Docker, ResourceKind::Process, "simx");
        process.cpu_percent = 9.0;
        process.source = Some("container-id".to_string());
        let mut windows = resource(EnvironmentKind::Windows, ResourceKind::Process, "worker");
        windows.cpu_percent = 5.0;
        let mut rows = vec![process, windows, container];

        prepare_flat_resources(&mut rows, &options);

        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].kind, ResourceKind::Container);
        assert_eq!(rows[1].name, "simx");
    }
}
