use crate::attribution;
use crate::collector::{
    AdditionalStreamCollector, PrimaryStreamCollector, StreamAdditionalSnapshots,
    StreamCollectorPlan,
};
use crate::docker::DockerUsage;
use crate::model::{ContainerProcessUsage, ResourceUsage};
use crate::monitor::{MonitorConfig, MonitorSnapshot};
use crate::windows_app::WindowsMetadata;
use crate::wslc::WslcUsage;
use crate::{docker, sampler, windows, windows_app, wslc};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

const STARTUP_WARMUP: Duration = Duration::from_millis(150);
const SLOW_COLLECTOR_MIN_INTERVAL: Duration = Duration::from_secs(2);

type WindowsUpdate = (
    Vec<ResourceUsage>,
    u32,
    Option<f64>,
    Option<crate::cpu_accounting::Breakdown>,
);

enum Event {
    HostCpuCount(u32),
    HostMemory(std::time::Instant, Option<crate::model::HostMemory>),
    CollectorWarnings(Vec<String>),
    Linux(Normalized<Result<Vec<ResourceUsage>, String>>),
    Windows(std::time::Instant, Result<WindowsUpdate, String>),
    WindowsMetadata(Result<WindowsMetadata, String>),
    ExtraWsl(Normalized<Result<ExtraWslUpdate, String>>),
    WslcAggregate(Normalized<Result<WslcUsage, String>>),
    WslcDetails(Normalized<WslcUsage>),
    DockerAggregate(Normalized<Result<DockerUsage, String>>),
    DockerDetails(Normalized<DockerUsage>),
}

struct Normalized<T> {
    action_scope: Option<crate::action::Scope>,
    cpu_count: u32,
    system_cpu: Option<f64>,
    kernel_sample: Option<crate::linux_cpu::Sample>,
    value: T,
}

impl<T> Normalized<T> {
    fn new(cpu_count: u32, value: T) -> Self {
        Self {
            action_scope: None,
            cpu_count,
            value,
            system_cpu: None,
            kernel_sample: None,
        }
    }
}

#[derive(Default)]
struct ExtraWslUpdate {
    rows: Vec<ResourceUsage>,
    running_sources: BTreeSet<String>,
    successful_sources: BTreeSet<String>,
    failures: BTreeMap<String, String>,
}

impl Event {
    fn name(&self) -> &'static str {
        match self {
            Self::HostCpuCount(_) => "Windows host CPU",
            Self::HostMemory(..) => "Windows host RAM",
            Self::CollectorWarnings(_) => "WSL collector plan",
            Self::Linux(_) => "current WSL",
            Self::Windows(..) => "Windows",
            Self::WindowsMetadata(_) => "Windows applications",
            Self::ExtraWsl(_) => "additional WSL",
            Self::WslcAggregate(_) | Self::WslcDetails(_) => "WSLC",
            Self::DockerAggregate(_) | Self::DockerDetails(_) => "Docker",
        }
    }
}

#[derive(Default)]
struct Aggregate {
    action_scope: Option<crate::action::Scope>,
    guest_cpu: crate::guest_cpu::History,
    wsl_cpu_percent: Option<f64>,
    host_cpu_percent: Option<f64>,
    cpu_breakdown: Option<crate::cpu_accounting::Breakdown>,
    host_memory: Option<crate::model::HostMemory>,
    host_history: crate::history::HostHistory,
    host_cpu_count: u32,
    host_cpu_authoritative: bool,
    linux: Vec<ResourceUsage>,
    windows: Vec<ResourceUsage>,
    windows_metadata: WindowsMetadata,
    extra_wsl: BTreeMap<String, Vec<ResourceUsage>>,
    extra_wsl_errors: BTreeMap<String, String>,
    wslc: WslcUsage,
    docker: DockerUsage,
    wslc_detail_warnings: Vec<String>,
    docker_detail_warnings: Vec<String>,
    normalized_collectors: BTreeSet<&'static str>,
    pending: BTreeSet<&'static str>,
    errors: BTreeMap<&'static str, String>,
    collector_warnings: Vec<String>,
}

impl Aggregate {
    fn new(config: &MonitorConfig) -> Self {
        let mut pending = BTreeSet::from(["current WSL"]);
        let mut normalized_collectors = BTreeSet::from(["current WSL"]);
        if !config.wsl_only {
            pending.extend(["Windows", "Windows applications", "additional WSL"]);
            normalized_collectors.insert("additional WSL");
            if !config.no_wslc {
                pending.insert("WSLC");
                normalized_collectors.insert("WSLC");
            }
        }
        if !config.no_docker {
            pending.insert("Docker");
            normalized_collectors.insert("Docker");
        }
        Self {
            host_cpu_count: fallback_cpu_count(),
            host_history: crate::history::HostHistory::new(
                std::time::Instant::now(),
                config.interval,
            ),
            host_cpu_authoritative: config.wsl_only,
            normalized_collectors,
            pending,
            ..Self::default()
        }
    }

    fn apply(&mut self, event: Event) {
        if let Event::HostMemory(captured_at, memory) = event {
            self.host_memory = memory;
            self.host_history.memory.record(
                captured_at,
                memory.and_then(|memory| {
                    memory
                        .used_bytes()
                        .map(|used| 100.0 * used as f64 / memory.total_bytes as f64)
                }),
            );
            return;
        }
        let name = event.name();
        if let Event::HostCpuCount(count) = &event {
            if self.host_cpu_count != *count {
                self.host_cpu_percent = None;
                self.cpu_breakdown = None;
                self.wsl_cpu_percent = None;
                self.guest_cpu = Default::default();
                self.linux.clear();
                self.extra_wsl.clear();
                self.wslc = WslcUsage::default();
                self.docker = DockerUsage::default();
                self.wslc_detail_warnings.clear();
                self.docker_detail_warnings.clear();
                self.pending
                    .extend(self.normalized_collectors.iter().copied());
            }
            self.host_cpu_count = *count;
            self.host_cpu_authoritative = true;
            return;
        }
        if let Event::CollectorWarnings(warnings) = &event {
            self.collector_warnings.clone_from(warnings);
            return;
        }
        if event.has_stale_normalization(self.host_cpu_authoritative, self.host_cpu_count) {
            return;
        }
        if let Event::WslcDetails(normalized) = &event {
            let usage = &normalized.value;
            for current in &self.wslc.resources {
                let Some(detail) = usage
                    .process_resources
                    .iter()
                    .find(|item| item.resource.id == current.id)
                else {
                    continue;
                };
                if let Some(existing) = self
                    .wslc
                    .process_resources
                    .iter_mut()
                    .find(|item| item.resource.id == current.id)
                {
                    existing.resource.clone_from(current);
                    existing.processes.clone_from(&detail.processes);
                    existing.host_pids.clone_from(&detail.host_pids);
                } else {
                    self.wslc.process_resources.push(ContainerProcessUsage {
                        resource: current.clone(),
                        processes: detail.processes.clone(),
                        details_failed: false,
                        host_pids: detail.host_pids.clone(),
                    });
                }
            }
            self.wslc_detail_warnings.clone_from(&usage.warnings);
            return;
        }
        if let Event::DockerDetails(normalized) = &event {
            let usage = &normalized.value;
            for current in &mut self.docker.resources {
                if let Some(detail) = usage
                    .resources
                    .iter()
                    .find(|item| item.resource.id == current.resource.id)
                {
                    current.processes.clone_from(&detail.processes);
                    current.details_failed = detail.details_failed;
                }
            }
            self.docker_detail_warnings.clone_from(&usage.warnings);
            return;
        }
        let warming_up = matches!(
            &event,
            Event::ExtraWsl(Normalized { value: Ok(update), .. })
                if !update.running_sources.is_subset(&update.successful_sources)
                    && update.failures.is_empty()
        );
        if warming_up {
            // A newly discovered distro needs its own baseline even when the
            // other distros already have process deltas.
            self.pending.insert(name);
        } else {
            self.pending.remove(name);
        }
        let result = match event {
            Event::HostCpuCount(_) => unreachable!(),
            Event::HostMemory(..) => unreachable!(),
            Event::CollectorWarnings(_) => unreachable!(),
            Event::Linux(value) => {
                self.action_scope = None;
                self.wsl_cpu_percent = None;
                self.guest_cpu.kernel(value.kernel_sample.as_ref());
                value.value.map(|rows| {
                    self.action_scope = value.action_scope;
                    self.linux = rows;
                    self.wsl_cpu_percent = value.system_cpu;
                })
            }
            Event::Windows(captured_at, value) => {
                self.host_cpu_percent = None;
                self.cpu_breakdown = None;
                self.host_history.cpu.record(
                    captured_at,
                    value.as_ref().ok().and_then(|(_, _, total, _)| *total),
                );
                if value.is_err() {
                    self.host_memory = None;
                    self.host_history.memory.record(captured_at, None);
                }
                value.map(|(rows, count, total, breakdown)| {
                    self.windows = rows;
                    self.host_cpu_count = count;
                    self.host_cpu_percent = total;
                    self.cpu_breakdown = breakdown;
                })
            }
            Event::WindowsMetadata(value) => value.map(|metadata| {
                self.windows_metadata = metadata;
            }),
            Event::ExtraWsl(value) => value.value.map(|update| {
                self.extra_wsl
                    .retain(|source, _| update.running_sources.contains(source));
                for source in update.successful_sources {
                    let rows = update
                        .rows
                        .iter()
                        .filter(|row| crate::buildkit::distro(row) == Some(source.as_str()))
                        .cloned()
                        .collect();
                    self.extra_wsl.insert(source, rows);
                }
                self.extra_wsl_errors = update.failures;
            }),
            Event::WslcAggregate(value) => value.value.map(|mut usage| {
                self.guest_cpu.containers(2, &usage.cpu_probes);
                usage.process_resources = self
                    .wslc
                    .process_resources
                    .iter()
                    .filter_map(|old| {
                        usage
                            .resources
                            .iter()
                            .find(|current| current.id == old.resource.id)
                            .map(|current| ContainerProcessUsage {
                                resource: current.clone(),
                                processes: old.processes.clone(),
                                details_failed: false,
                                host_pids: old.host_pids.clone(),
                            })
                    })
                    .collect();
                self.wslc = usage;
            }),
            Event::WslcDetails(_) => unreachable!(),
            Event::DockerAggregate(value) => value.value.map(|mut usage| {
                self.guest_cpu.containers(3, &usage.cpu_probes);
                for item in &mut usage.resources {
                    if let Some(old) = self
                        .docker
                        .resources
                        .iter()
                        .find(|old| old.resource.id == item.resource.id)
                    {
                        item.processes.clone_from(&old.processes);
                        item.details_failed = old.details_failed;
                    }
                }
                self.docker = usage;
            }),
            Event::DockerDetails(_) => unreachable!(),
        };
        match result {
            Ok(()) => {
                self.errors.remove(name);
            }
            Err(error) => {
                self.errors.insert(name, error);
            }
        }
    }

    fn snapshot(&self, config: &MonitorConfig) -> MonitorSnapshot {
        let mut warnings: Vec<String> = self.errors.values().cloned().collect();
        warnings.extend(self.collector_warnings.iter().cloned());
        warnings.extend(
            self.extra_wsl_errors
                .iter()
                .map(|(source, error)| format!("additional WSL {source} unavailable: {error}")),
        );
        warnings.extend(self.wslc.warnings.iter().cloned());
        warnings.extend(self.wslc_detail_warnings.iter().cloned());
        warnings.extend(self.docker.warnings.iter().cloned());
        warnings.extend(self.docker_detail_warnings.iter().cloned());
        if !config.wsl_only && !self.pending.contains("Windows") && self.cpu_breakdown.is_none() {
            warnings
                .push("Host CPU partition counters unavailable or inconsistent; CPU is N/A".into());
        }
        if !self.pending.is_empty() {
            warnings.push(format!(
                "loading: {}",
                self.pending.iter().copied().collect::<Vec<_>>().join(", ")
            ));
        }
        if !config.wsl_only && !self.host_cpu_authoritative {
            warnings.push(
                "non-Windows CPU is provisional until the Windows host CPU count is available"
                    .to_string(),
            );
        }
        if config.wsl_only {
            warnings.push(if cfg!(windows) {
                "--wsl-only uses the Windows host logical CPU count; host-process collection is disabled"
            } else {
                "--wsl-only uses the WSL-visible logical CPU count"
            }.to_string());
        }

        let ready = |name| !self.pending.contains(name) && !self.errors.contains_key(name);
        let normalized = self.host_cpu_authoritative;
        let linux_ready = normalized
            && ready("current WSL")
            && (config.wsl_only || ready("additional WSL"))
            && self.extra_wsl_errors.is_empty()
            && self.collector_warnings.is_empty();
        let mut linux = self.linux.clone();
        linux.extend(self.extra_wsl.values().flatten().cloned());
        let docker_stats_available = !config.no_docker
            && ready("Docker")
            && self.docker.available
            && self.docker.warnings.is_empty();
        let mut docker = if docker_stats_available {
            self.docker.resources.clone()
        } else {
            Vec::new()
        };
        docker::attach_wsl_processes(&mut linux, &mut docker);
        let builds = crate::buildkit::take_usage(&mut linux, !config.no_docker);
        docker.extend(builds);
        let hosts: Vec<_> = self
            .windows
            .iter()
            .filter(|row| attribution::is_host_resource(row))
            .cloned()
            .collect();
        let mut tree = attribution::build_tree_with_docker(
            self.host_cpu_count,
            &hosts,
            &linux,
            &self.wslc.resources,
            &docker,
        );
        attribution::attach_wslc_processes(&mut tree, &self.wslc.process_resources);
        if config.collect_windows_applications && !config.wsl_only {
            tree.windows_applications =
                windows_app::group_processes(&self.windows, &self.windows_metadata);
        }
        let mut resources = linux;
        resources.extend(self.windows.clone());
        resources.extend(self.wslc.resources.clone());
        if config.show_container_processes {
            resources.extend(
                self.wslc
                    .process_resources
                    .iter()
                    .flat_map(|item| item.processes.iter().cloned()),
            );
            resources.extend(
                docker
                    .iter()
                    .flat_map(|item| item.processes.iter().cloned()),
            );
        }
        resources.extend(docker.iter().map(|item| item.resource.clone()));
        let docker_ready = linux_ready && docker_stats_available;
        let mut summary = self.guest_cpu.summarize(
            &resources,
            [
                !config.wsl_only && ready("Windows"),
                linux_ready,
                normalized
                    && !config.wsl_only
                    && !config.no_wslc
                    && ready("WSLC")
                    && self.wslc.available
                    && self.wslc.warnings.is_empty(),
                docker_ready,
            ],
            config.interval,
            &mut warnings,
        );
        summary.set_wsl_cpu(normalized.then_some(self.wsl_cpu_percent).flatten());
        let mut snapshot = MonitorSnapshot::from_collected(resources, tree, warnings, config);
        snapshot.action_scope = self.action_scope.clone();
        snapshot.host_cpu_percent = self.host_cpu_percent;
        snapshot.cpu_breakdown = self.cpu_breakdown;
        snapshot.host_memory = self.host_memory;
        snapshot.host_history = self.host_history.clone();
        snapshot.environment_summary = summary;
        let mut targets = Vec::new();
        if !config.wsl_only && !config.no_wslc {
            targets.extend(self.wslc.resources.iter().map(|r| (2, r.id.as_str())));
        }
        if !config.no_docker {
            targets.extend(docker.iter().map(|r| (3, r.resource.id.as_str())));
        }
        let containers_ready = (config.no_docker || docker_ready)
            && (config.wsl_only || config.no_wslc || ready("WSLC"));
        crate::guest_cpu::apply(
            &mut snapshot,
            &self.guest_cpu,
            &targets,
            containers_ready && normalized,
            config.interval,
        );
        snapshot
    }
}

impl Event {
    fn has_stale_normalization(&self, authoritative: bool, current_count: u32) -> bool {
        if !authoritative {
            return false;
        }
        match self {
            Self::Linux(value) => value.cpu_count != current_count,
            Self::ExtraWsl(value) => value.cpu_count != current_count,
            Self::WslcAggregate(value) => value.cpu_count != current_count,
            Self::WslcDetails(value) => value.cpu_count != current_count,
            Self::DockerAggregate(value) => value.cpu_count != current_count,
            Self::DockerDetails(value) => value.cpu_count != current_count,
            Self::HostCpuCount(_)
            | Self::HostMemory(..)
            | Self::CollectorWarnings(_)
            | Self::Windows(..)
            | Self::WindowsMetadata(_) => false,
        }
    }
}

fn reuse_wslc_processes(
    usage: &mut WslcUsage,
    cached: Option<&Normalized<WslcUsage>>,
    cpu_count: u32,
) {
    usage.process_resources = cached
        .filter(|old| old.cpu_count == cpu_count)
        .map(|old| {
            old.value
                .process_resources
                .iter()
                .filter(|old| usage.resources.iter().any(|row| row.id == old.resource.id))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
}

fn reuse_docker_processes(
    usage: &mut DockerUsage,
    cached: Option<&Normalized<DockerUsage>>,
    cpu_count: u32,
) {
    let Some(old) = cached.filter(|old| old.cpu_count == cpu_count) else {
        for item in &mut usage.resources {
            item.processes.clear();
        }
        return;
    };
    for item in &mut usage.resources {
        if let Some(old) = old
            .value
            .resources
            .iter()
            .find(|old| old.resource.id == item.resource.id)
        {
            item.processes.clone_from(&old.processes);
        }
    }
}

pub fn run(
    config: Arc<Mutex<MonitorConfig>>,
    distro: Option<String>,
    details: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    output: mpsc::Sender<Result<MonitorSnapshot, String>>,
) {
    let initial = match config.lock() {
        Ok(value) => value.clone(),
        Err(_) => return,
    };
    let collector_plan = match StreamCollectorPlan::native(distro.as_deref()) {
        Ok(plan) => plan,
        Err(error) => {
            let _ = output.send(Err(error.to_string()));
            return;
        }
    };
    #[cfg(windows)]
    let initial_count =
        match select_initial_cpu_count(initial.wsl_only, fallback_cpu_count(), || {
            windows::host_logical_cpu_count().map_err(|error| error.to_string())
        }) {
            Ok(count) => count,
            Err(error) => {
                let _ = output.send(Err(format!("Windows host CPU count unavailable: {error}")));
                return;
            }
        };
    #[cfg(not(windows))]
    let initial_count = fallback_cpu_count();
    let host_cpu_count = Arc::new(AtomicU32::new(initial_count));
    let (sender, receiver) = mpsc::channel();
    #[cfg(windows)]
    if initial.wsl_only {
        let _ = sender.send(Event::HostCpuCount(initial_count));
    }
    let _ = sender.send(Event::CollectorWarnings(collector_plan.warnings));
    spawn_primary_processes(
        collector_plan.primary,
        sender.clone(),
        Arc::clone(&stop),
        Arc::clone(&host_cpu_count),
        initial.interval,
        initial.no_docker,
    );
    if !initial.wsl_only {
        spawn_additional_processes(
            collector_plan.additional,
            sender.clone(),
            Arc::clone(&stop),
            Arc::clone(&host_cpu_count),
            initial.interval,
            initial.no_docker,
        );
    }
    if !initial.wsl_only {
        spawn_windows(
            sender.clone(),
            Arc::clone(&stop),
            Arc::clone(&host_cpu_count),
            initial.interval,
        );
        spawn_windows_metadata(sender.clone(), Arc::clone(&stop));
        if !initial.no_wslc {
            spawn_wslc(
                sender.clone(),
                Arc::clone(&stop),
                Arc::clone(&host_cpu_count),
                Arc::clone(&details),
                initial.interval,
            );
        }
    }
    if !initial.no_docker {
        spawn_docker(
            sender,
            Arc::clone(&stop),
            Arc::clone(&host_cpu_count),
            details,
            initial.interval,
        );
    }

    let mut aggregate = Aggregate::new(&initial);
    let _ = output.send(Ok(aggregate.snapshot(&initial)));
    while !stop.load(Ordering::Relaxed) {
        let Ok(event) = receiver.recv_timeout(Duration::from_millis(100)) else {
            continue;
        };
        aggregate.apply(event);
        let current = match config.lock() {
            Ok(value) => value.clone(),
            Err(_) => break,
        };
        if output.send(Ok(aggregate.snapshot(&current))).is_err() {
            break;
        }
    }
}

fn spawn_primary_processes(
    collector: PrimaryStreamCollector,
    sender: mpsc::Sender<Event>,
    stop: Arc<AtomicBool>,
    cpus: Arc<AtomicU32>,
    interval: Duration,
    no_docker: bool,
) {
    thread::spawn(move || {
        let mut primary_before: Option<(crate::model::Snapshot, Option<u32>)> = None;
        let mut delay = Duration::ZERO;
        while wait(&stop, delay) {
            let started = std::time::Instant::now();
            let capture_count = cpus.load(Ordering::Relaxed);
            match collector.snapshot() {
                Ok(mut after) => {
                    if no_docker {
                        crate::buildkit::normalize_disabled_snapshot(&mut after);
                    }
                    let had_baseline = primary_before.is_some();
                    let count = match cpus.load(Ordering::Relaxed) {
                        0 => fallback_cpu_count(),
                        count => count,
                    };
                    let stable_count = (capture_count == count).then_some(count);
                    if let Some((old, old_count)) = &mut primary_before {
                        if no_docker {
                            crate::buildkit::normalize_disabled_snapshot(old);
                        }
                        let rows = sampler::calculate_usage(old, &after, count);
                        let mut update = Normalized::new(count, Ok(rows));
                        update.action_scope = after
                            .system_cpu
                            .as_ref()
                            .and_then(|s| s.action_scope.clone());
                        update.system_cpu =
                            stable_kernel_usage(old, &after, *old_count, stable_count);
                        if update.system_cpu.is_some() {
                            update.kernel_sample = after.system_cpu.clone();
                        }
                        if sender.send(Event::Linux(update)).is_err() {
                            break;
                        }
                    }
                    primary_before = Some((after, stable_count));
                    delay = if had_baseline {
                        remaining_sample_delay(interval, started.elapsed())
                    } else {
                        STARTUP_WARMUP
                    };
                }
                Err(error) => {
                    let count = cpus.load(Ordering::Relaxed);
                    if sender
                        .send(Event::Linux(Normalized::new(count, Err(error.to_string()))))
                        .is_err()
                    {
                        break;
                    }
                    delay = remaining_sample_delay(interval, started.elapsed());
                }
            }
        }
    });
}

fn spawn_additional_processes(
    mut collector: AdditionalStreamCollector,
    sender: mpsc::Sender<Event>,
    stop: Arc<AtomicBool>,
    cpus: Arc<AtomicU32>,
    interval: Duration,
    no_docker: bool,
) {
    thread::spawn(move || {
        let cadence = additional_process_cadence(interval);
        let mut before = BTreeMap::<String, crate::model::Snapshot>::new();
        let mut delay = Duration::ZERO;
        while wait(&stop, delay) {
            let started = std::time::Instant::now();
            let count = cpus.load(Ordering::Relaxed).max(1);
            match collector.snapshot() {
                Ok(after) => {
                    let update = calculate_additional_update(&mut before, after, count, no_docker);
                    if sender
                        .send(Event::ExtraWsl(Normalized::new(count, Ok(update))))
                        .is_err()
                    {
                        break;
                    }
                }
                Err(error) => {
                    if sender
                        .send(Event::ExtraWsl(Normalized::new(count, Err(error))))
                        .is_err()
                    {
                        break;
                    }
                }
            }
            delay = remaining_sample_delay(cadence, started.elapsed());
        }
    });
}

fn calculate_additional_update(
    before: &mut BTreeMap<String, crate::model::Snapshot>,
    mut after: StreamAdditionalSnapshots,
    cpu_count: u32,
    no_docker: bool,
) -> ExtraWslUpdate {
    if no_docker {
        for (_, snapshot) in &mut after.snapshots {
            crate::buildkit::normalize_disabled_snapshot(snapshot);
        }
    }
    let successful_sources = after
        .snapshots
        .iter()
        .filter(|(name, _)| before.contains_key(name))
        .map(|(name, _)| name.clone())
        .collect();
    let mut rows = Vec::new();
    for (name, snapshot) in &after.snapshots {
        if let Some(old) = before.get_mut(name) {
            if no_docker {
                crate::buildkit::normalize_disabled_snapshot(old);
            }
            rows.extend(sampler::calculate_usage(old, snapshot, cpu_count));
        }
    }
    before.retain(|name, _| after.running_sources.contains(name));
    for (name, snapshot) in after.snapshots {
        before.insert(name, snapshot);
    }
    ExtraWslUpdate {
        rows,
        running_sources: after.running_sources,
        successful_sources,
        failures: after.failures,
    }
}

fn additional_process_cadence(interval: Duration) -> Duration {
    interval.max(SLOW_COLLECTOR_MIN_INTERVAL)
}

fn spawn_windows(
    sender: mpsc::Sender<Event>,
    stop: Arc<AtomicBool>,
    cpus: Arc<AtomicU32>,
    interval: Duration,
) {
    thread::spawn(move || sample_windows(sender, stop, cpus, interval));
}

fn spawn_windows_metadata(sender: mpsc::Sender<Event>, stop: Arc<AtomicBool>) {
    thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            let event = match windows::application_metadata() {
                Ok(metadata) => Event::WindowsMetadata(Ok(metadata)),
                Err(error) => Event::WindowsMetadata(Err(format!(
                    "Windows application metadata unavailable: {error}"
                ))),
            };
            if sender.send(event).is_err() {
                break;
            }
            if !wait(&stop, Duration::from_secs(10)) {
                break;
            }
        }
    });
}

fn sample_windows(
    sender: mpsc::Sender<Event>,
    stop: Arc<AtomicBool>,
    cpus: Arc<AtomicU32>,
    interval: Duration,
) {
    let mut before: Option<crate::model::WindowsSnapshot> = None;
    let mut first_measurement = true;
    let mut delay = Duration::ZERO;
    while wait(&stop, delay) {
        let started = std::time::Instant::now();
        match windows::snapshot() {
            Ok(after) => {
                let after = if let Some(old) = before.as_ref().filter(|_| first_measurement) {
                    first_measurement = false;
                    windows::retry_initial_cpu_sample(old, after, windows::snapshot)
                } else {
                    after
                };
                let captured_at = after.snapshot.captured_at;
                let count = after.host_logical_cpu_count;
                cpus.store(count, Ordering::Relaxed);
                if sender.send(Event::HostCpuCount(count)).is_err() {
                    break;
                }
                if sender
                    .send(Event::HostMemory(captured_at, after.host_memory))
                    .is_err()
                {
                    break;
                }
                if let Some(old) = &before {
                    let rows = windows::calculate_usage(old, &after);
                    let breakdown = windows::cpu_breakdown(old, &after);
                    let total = breakdown.map(|cpu| cpu.total);
                    if sender
                        .send(Event::Windows(
                            captured_at,
                            Ok((rows, count, total, breakdown)),
                        ))
                        .is_err()
                    {
                        break;
                    }
                }
                before = Some(after);
            }
            Err(error) => {
                if sender
                    .send(Event::Windows(
                        std::time::Instant::now(),
                        Err(format!("Windows collector unavailable: {error}")),
                    ))
                    .is_err()
                {
                    break;
                }
            }
        }
        delay = remaining_sample_delay(interval, started.elapsed());
    }
}

fn remaining_sample_delay(interval: Duration, elapsed: Duration) -> Duration {
    // Start-to-start cadence. Slow calls run back-to-back, never overlapping or
    // trying to catch up with concurrent queries from the same collector.
    interval.saturating_sub(elapsed)
}

fn spawn_wslc(
    sender: mpsc::Sender<Event>,
    stop: Arc<AtomicBool>,
    cpus: Arc<AtomicU32>,
    details: Arc<AtomicBool>,
    interval: Duration,
) {
    let (detail_sender, detail_receiver) = mpsc::sync_channel::<(WslcUsage, u32)>(1);
    let detail_events = sender.clone();
    let detail_stop = Arc::clone(&stop);
    thread::spawn(move || {
        let mut last_details: Option<Normalized<WslcUsage>> = None;
        while !detail_stop.load(Ordering::Relaxed) {
            let Ok((mut usage, count)) = detail_receiver.recv_timeout(Duration::from_millis(100))
            else {
                continue;
            };
            reuse_wslc_processes(&mut usage, last_details.as_ref(), count);
            usage.warnings.clear();
            wslc::populate_processes(&mut usage, count);
            last_details = Some(Normalized::new(count, usage.clone()));
            if detail_events
                .send(Event::WslcDetails(Normalized::new(count, usage)))
                .is_err()
            {
                break;
            }
        }
    });
    thread::spawn(move || {
        let cadence = interval.max(SLOW_COLLECTOR_MIN_INTERVAL);
        while let Some(count) = ready_cpu_count(&stop, &cpus) {
            let started = std::time::Instant::now();
            match wslc::aggregate_usage(count) {
                Ok(usage) => {
                    if sender
                        .send(Event::WslcAggregate(Normalized::new(
                            count,
                            Ok(usage.clone()),
                        )))
                        .is_err()
                    {
                        break;
                    }
                    if details.load(Ordering::Relaxed) {
                        let _ = detail_sender.try_send((usage, count));
                    }
                }
                Err(error) => {
                    if sender
                        .send(Event::WslcAggregate(Normalized::new(
                            count,
                            Err(format!("WSLC collector unavailable: {error}")),
                        )))
                        .is_err()
                    {
                        break;
                    }
                }
            }
            if !wait(&stop, remaining_sample_delay(cadence, started.elapsed())) {
                break;
            }
        }
    });
}

fn spawn_docker(
    sender: mpsc::Sender<Event>,
    stop: Arc<AtomicBool>,
    cpus: Arc<AtomicU32>,
    details: Arc<AtomicBool>,
    interval: Duration,
) {
    let (detail_sender, detail_receiver) = mpsc::sync_channel::<(DockerUsage, u32)>(1);
    let detail_events = sender.clone();
    let detail_stop = Arc::clone(&stop);
    thread::spawn(move || {
        let mut last_details: Option<Normalized<DockerUsage>> = None;
        while !detail_stop.load(Ordering::Relaxed) {
            let Ok((mut usage, count)) = detail_receiver.recv_timeout(Duration::from_millis(100))
            else {
                continue;
            };
            reuse_docker_processes(&mut usage, last_details.as_ref(), count);
            usage.warnings.clear();
            docker::populate_processes(&mut usage, count);
            last_details = Some(Normalized::new(count, usage.clone()));
            if detail_events
                .send(Event::DockerDetails(Normalized::new(count, usage)))
                .is_err()
            {
                break;
            }
        }
    });
    thread::spawn(move || {
        let cadence = interval.max(SLOW_COLLECTOR_MIN_INTERVAL);
        while let Some(count) = ready_cpu_count(&stop, &cpus) {
            let started = std::time::Instant::now();
            match docker::aggregate_usage(count) {
                Ok(usage) => {
                    if sender
                        .send(Event::DockerAggregate(Normalized::new(
                            count,
                            Ok(usage.clone()),
                        )))
                        .is_err()
                    {
                        break;
                    }
                    if details.load(Ordering::Relaxed) {
                        let _ = detail_sender.try_send((usage, count));
                    }
                }
                Err(error) => {
                    if sender
                        .send(Event::DockerAggregate(Normalized::new(
                            count,
                            Err(format!("Docker collector unavailable: {error}")),
                        )))
                        .is_err()
                    {
                        break;
                    }
                }
            }
            if !wait(&stop, remaining_sample_delay(cadence, started.elapsed())) {
                break;
            }
        }
    });
}

fn wait(stop: &AtomicBool, duration: Duration) -> bool {
    let mut remaining = duration;
    while !remaining.is_zero() && !stop.load(Ordering::Relaxed) {
        let step = remaining.min(Duration::from_millis(50));
        thread::sleep(step);
        remaining = remaining.saturating_sub(step);
    }
    !stop.load(Ordering::Relaxed)
}

fn ready_cpu_count(stop: &AtomicBool, cpus: &AtomicU32) -> Option<u32> {
    loop {
        let count = cpus.load(Ordering::Relaxed);
        if count > 0 {
            return Some(count);
        }
        if !wait(stop, Duration::from_millis(50)) {
            return None;
        }
    }
}

fn fallback_cpu_count() -> u32 {
    thread::available_parallelism().map_or(1, |count| count.get() as u32)
}

#[cfg(any(windows, test))]
fn select_initial_cpu_count(
    wsl_only: bool,
    visible: u32,
    host: impl FnOnce() -> Result<u32, String>,
) -> Result<u32, String> {
    let count = if wsl_only { host()? } else { visible };
    if count == 0 {
        Err("zero logical CPU count".into())
    } else {
        Ok(count)
    }
}

fn stable_kernel_usage(
    before: &crate::model::Snapshot,
    after: &crate::model::Snapshot,
    before_count: Option<u32>,
    after_count: Option<u32>,
) -> Option<f64> {
    let count = after_count?;
    (before_count == Some(count))
        .then(|| crate::linux_cpu::usage(before, after, count))
        .flatten()
}

#[cfg(test)]
mod tests {
    #[test]
    fn windows_wsl_only_requires_host_count_without_affinity_fallback() {
        assert_eq!(
            super::select_initial_cpu_count(true, 2, || Ok(16)).unwrap(),
            16
        );
        assert!(super::select_initial_cpu_count(true, 2, || Err("unavailable".into())).is_err());
        assert!(super::select_initial_cpu_count(true, 2, || Ok(0)).is_err());
        assert_eq!(
            super::select_initial_cpu_count(false, 2, || panic!(
                "normal mode discovers asynchronously"
            ))
            .unwrap(),
            2
        );
    }

    #[test]
    fn system_cpu_requires_stable_host_count_across_both_captures() {
        let mut before = empty_snapshot();
        let mut after = empty_snapshot();
        before.system_cpu =
            crate::linux_cpu::Sample::parse("cpu 100 0 0 0 0 0 0\ncpu0 0", "10", "boot", 100.0);
        after.system_cpu =
            crate::linux_cpu::Sample::parse("cpu 200 0 0 0 0 0 0\ncpu0 0", "11", "boot", 100.0);
        assert_eq!(
            super::stable_kernel_usage(&before, &after, Some(16), Some(16)),
            Some(6.25)
        );
        for (old, new) in [
            (Some(8), Some(16)),
            (None, Some(16)),
            (Some(16), None),
            (Some(0), Some(0)),
        ] {
            assert!(super::stable_kernel_usage(&before, &after, old, new).is_none());
        }
    }
    use super::{
        additional_process_cadence, calculate_additional_update, fallback_cpu_count,
        reuse_docker_processes, reuse_wslc_processes, wait, Aggregate, Event, ExtraWslUpdate,
        Normalized,
    };
    use crate::collector::StreamAdditionalSnapshots;
    use crate::docker::DockerUsage;
    use crate::model::{ContainerProcessUsage, EnvironmentKind, ResourceKind, ResourceUsage};
    use crate::monitor::MonitorConfig;
    use crate::windows_app::{WindowsMetadata, WindowsProcessMetadata};
    use crate::wslc::WslcUsage;
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::{atomic::AtomicBool, atomic::Ordering, Arc};
    use std::thread;
    use std::time::{Duration, Instant};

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

    fn row(environment: EnvironmentKind, kind: ResourceKind, id: &str) -> ResourceUsage {
        ResourceUsage {
            environment,
            source: None,
            kind,
            id: id.into(),
            pid: None,
            start_id: None,
            docker_container_ids: Vec::new(),
            container_id: None,
            ppid: None,
            name: id.into(),
            args: None,
            cpu_percent: 1.0,
            cpu_time_seconds: None,
            memory_bytes: 1,
        }
    }

    fn normalized<T>(value: T) -> Normalized<T> {
        Normalized::new(fallback_cpu_count(), value)
    }

    fn empty_docker_stats() -> DockerUsage {
        DockerUsage {
            available: true,
            ..DockerUsage::default()
        }
    }

    fn empty_snapshot() -> crate::model::Snapshot {
        crate::model::Snapshot {
            system_cpu: None,
            captured_at: Instant::now(),
            processes: Vec::new(),
        }
    }

    #[test]
    fn additional_process_cadence_keeps_the_existing_two_second_floor() {
        assert_eq!(
            additional_process_cadence(Duration::from_millis(100)),
            Duration::from_secs(2)
        );
        assert_eq!(
            additional_process_cadence(Duration::from_secs(3)),
            Duration::from_secs(3)
        );
    }

    #[test]
    fn additional_baseline_survives_failure_but_is_removed_when_stopped() {
        let mut before = BTreeMap::new();
        calculate_additional_update(
            &mut before,
            StreamAdditionalSnapshots {
                snapshots: vec![("Ubuntu-2".into(), empty_snapshot())],
                running_sources: BTreeSet::from(["Ubuntu-2".into()]),
                failures: BTreeMap::new(),
            },
            8,
            false,
        );
        assert!(before.contains_key("Ubuntu-2"));

        calculate_additional_update(
            &mut before,
            StreamAdditionalSnapshots {
                running_sources: BTreeSet::from(["Ubuntu-2".into()]),
                failures: BTreeMap::from([("Ubuntu-2".into(), "failed".into())]),
                ..StreamAdditionalSnapshots::default()
            },
            8,
            false,
        );
        assert!(before.contains_key("Ubuntu-2"));

        calculate_additional_update(&mut before, StreamAdditionalSnapshots::default(), 8, false);
        assert!(!before.contains_key("Ubuntu-2"));
    }

    #[test]
    fn no_docker_additional_delta_survives_changing_buildkit_cgroup_metadata() {
        let process = |environment, source, cpu_time_secs| crate::model::ProcessSample {
            docker_container_ids: Vec::new(),
            key: crate::model::ProcessKey {
                environment,
                source,
                pid: 42,
                start_id: 7,
            },
            name: "worker".into(),
            cpu_time_secs,
            memory_bytes: 4096,
        };
        let captured_at = Instant::now();
        let snapshot = |process, offset_secs| crate::model::Snapshot {
            system_cpu: None,
            captured_at: captured_at + Duration::from_secs(offset_secs),
            processes: vec![process],
        };
        let mut before = BTreeMap::new();
        let baseline = calculate_additional_update(
            &mut before,
            StreamAdditionalSnapshots {
                snapshots: vec![(
                    "docker-desktop".into(),
                    snapshot(
                        process(
                            EnvironmentKind::Docker,
                            crate::buildkit::source(
                                "0::/docker/buildkit/job1",
                                Some("docker-desktop"),
                            ),
                            1.0,
                        ),
                        0,
                    ),
                )],
                running_sources: BTreeSet::from(["docker-desktop".into()]),
                failures: BTreeMap::new(),
            },
            1,
            true,
        );
        assert!(baseline.rows.is_empty());

        let update = calculate_additional_update(
            &mut before,
            StreamAdditionalSnapshots {
                snapshots: vec![(
                    "docker-desktop".into(),
                    snapshot(
                        process(EnvironmentKind::Wsl, Some("docker-desktop".into()), 2.0),
                        1,
                    ),
                )],
                running_sources: BTreeSet::from(["docker-desktop".into()]),
                failures: BTreeMap::new(),
            },
            1,
            true,
        );
        assert_eq!(update.rows.len(), 1);
        assert_eq!(update.rows[0].environment, EnvironmentKind::Wsl);
        assert_eq!(update.rows[0].cpu_percent, 100.0);
    }

    #[test]
    fn worker_wait_observes_shutdown_without_waiting_for_full_cadence() {
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let worker = thread::spawn(move || wait(&worker_stop, Duration::from_secs(2)));
        thread::sleep(Duration::from_millis(20));
        let shutdown_started = Instant::now();
        stop.store(true, Ordering::Relaxed);
        assert!(!worker.join().unwrap());
        assert!(shutdown_started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn additional_loading_waits_for_delta_or_no_running_distros() {
        let mut aggregate = Aggregate::new(&config());
        let mut before = BTreeMap::new();
        let sample = || StreamAdditionalSnapshots {
            snapshots: vec![("Debian".into(), empty_snapshot())],
            running_sources: BTreeSet::from(["Debian".into()]),
            failures: BTreeMap::new(),
        };
        let baseline =
            calculate_additional_update(&mut before, sample(), fallback_cpu_count(), false);
        assert!(baseline.successful_sources.is_empty());
        aggregate.apply(Event::ExtraWsl(normalized(Ok(baseline))));
        assert!(aggregate.pending.contains("additional WSL"));
        assert!(aggregate.extra_wsl.is_empty());

        let delta = calculate_additional_update(&mut before, sample(), fallback_cpu_count(), false);
        assert!(delta.successful_sources.contains("Debian"));
        aggregate.apply(Event::ExtraWsl(normalized(Ok(delta))));
        assert!(!aggregate.pending.contains("additional WSL"));

        let expanded = || StreamAdditionalSnapshots {
            snapshots: vec![
                ("Debian".into(), empty_snapshot()),
                ("docker-desktop".into(), empty_snapshot()),
            ],
            running_sources: BTreeSet::from(["Debian".into(), "docker-desktop".into()]),
            failures: BTreeMap::new(),
        };
        let baseline =
            calculate_additional_update(&mut before, expanded(), fallback_cpu_count(), false);
        assert_eq!(
            baseline.successful_sources,
            BTreeSet::from(["Debian".into()])
        );
        aggregate.apply(Event::ExtraWsl(normalized(Ok(baseline))));
        assert!(aggregate.pending.contains("additional WSL"));
        let delta =
            calculate_additional_update(&mut before, expanded(), fallback_cpu_count(), false);
        aggregate.apply(Event::ExtraWsl(normalized(Ok(delta))));
        assert!(!aggregate.pending.contains("additional WSL"));

        let mut aggregate = Aggregate::new(&config());
        let stopped = calculate_additional_update(
            &mut before,
            StreamAdditionalSnapshots::default(),
            fallback_cpu_count(),
            false,
        );
        aggregate.apply(Event::ExtraWsl(normalized(Ok(stopped))));
        assert!(!aggregate.pending.contains("additional WSL"));
    }

    #[test]
    fn partial_success_clears_loading_without_discarding_other_data() {
        let mut aggregate = Aggregate::new(&config());
        let row = ResourceUsage {
            environment: EnvironmentKind::Wsl,
            source: None,
            kind: ResourceKind::Process,
            id: "1".into(),
            pid: Some(1),
            start_id: None,
            docker_container_ids: Vec::new(),
            container_id: None,
            ppid: None,
            name: "work".into(),
            args: None,
            cpu_percent: 2.0,
            cpu_time_seconds: None,
            memory_bytes: 1,
        };
        aggregate.apply(Event::Linux(normalized(Ok(vec![row]))));
        let snapshot = aggregate.snapshot(&config());
        assert_eq!(snapshot.resources.len(), 1);
        assert!(snapshot
            .warnings
            .iter()
            .any(|warning| warning.contains("loading:")));
        let loading = snapshot
            .warnings
            .iter()
            .find(|warning| warning.starts_with("loading:"))
            .unwrap();
        assert!(!loading.contains("current WSL"));
    }

    #[test]
    fn collector_error_preserves_last_good_data() {
        let mut aggregate = Aggregate::new(&config());
        aggregate.apply(Event::Linux(normalized(Ok(Vec::new()))));
        aggregate.apply(Event::Linux(normalized(Err("failed".into()))));
        assert!(aggregate
            .snapshot(&config())
            .warnings
            .iter()
            .any(|warning| warning == "failed"));
    }

    #[test]
    fn additional_wsl_failure_preserves_only_that_distros_last_good_rows() {
        let mut aggregate = Aggregate::new(&config());
        let mut process = row(EnvironmentKind::Wsl, ResourceKind::Process, "42");
        process.source = Some("Ubuntu-2".into());
        aggregate.apply(Event::ExtraWsl(normalized(Ok(ExtraWslUpdate {
            rows: vec![process],
            running_sources: BTreeSet::from(["Ubuntu-2".into()]),
            successful_sources: BTreeSet::from(["Ubuntu-2".into()]),
            failures: BTreeMap::new(),
        }))));
        aggregate.apply(Event::ExtraWsl(normalized(Ok(ExtraWslUpdate {
            running_sources: BTreeSet::from(["Ubuntu-2".into()]),
            failures: BTreeMap::from([("Ubuntu-2".into(), "remote /proc failed".into())]),
            ..ExtraWslUpdate::default()
        }))));

        let snapshot = aggregate.snapshot(&config());
        assert!(snapshot
            .resources
            .iter()
            .any(|row| { row.source.as_deref() == Some("Ubuntu-2") && row.id == "42" }));
        assert!(snapshot
            .warnings
            .iter()
            .any(|warning| warning.contains("Ubuntu-2") && warning.contains("remote /proc")));
    }

    #[test]
    fn buildkit_from_additional_wsl_appears_once_under_docker_and_expires_with_its_source() {
        let mut config = config();
        config.no_wslc = true;
        config.show_container_processes = true;
        let mut aggregate = Aggregate::new(&config);
        aggregate.apply(Event::HostCpuCount(fallback_cpu_count()));
        aggregate.apply(Event::Linux(normalized(Ok(Vec::new()))));
        aggregate.wsl_cpu_percent = Some(20.0);
        aggregate.apply(Event::DockerAggregate(normalized(Ok(empty_docker_stats()))));
        let mut process = row(EnvironmentKind::Docker, ResourceKind::Process, "12897");
        process.pid = Some(12897);
        process.name = "git-remote-http".into();
        process.source =
            crate::buildkit::source("0::/docker/buildkit/job1", Some("docker-desktop"));
        process.cpu_percent = 2.0;
        let update = |rows| ExtraWslUpdate {
            rows,
            running_sources: BTreeSet::from(["docker-desktop".into()]),
            successful_sources: BTreeSet::from(["docker-desktop".into()]),
            failures: BTreeMap::new(),
        };
        aggregate.apply(Event::ExtraWsl(normalized(Ok(update(vec![process])))));
        let snapshot = aggregate.snapshot(&config);
        assert_eq!(snapshot.resources.len(), 2);
        assert!(snapshot
            .resources
            .iter()
            .all(|r| r.environment == EnvironmentKind::Docker));
        assert_eq!(snapshot.resources[0].kind, ResourceKind::Container);
        assert_eq!(snapshot.resources[1].pid, Some(12897));
        assert_eq!(snapshot.tree.docker_groups.len(), 1);
        assert_eq!(snapshot.tree.docker_groups[0].children.len(), 1);
        let rendered = crate::render::flat(&snapshot, crate::render::CpuScale::Host);
        assert!(rendered.contains("Docker  container           job1"));
        assert!(rendered.contains("[docker-desktop] BuildKit job1"));
        assert!(rendered.contains("git-remote-http"));
        assert_eq!(
            snapshot.environment_summary.0[3].unwrap().cpu_percent,
            Some(2.0)
        );
        assert_eq!(snapshot.environment_summary.0[1].unwrap().cpu_percent, None);
        assert_eq!(
            snapshot.environment_summary.0[1].unwrap().memory_bytes,
            Some(0)
        );
        assert!(snapshot.cpu_overlap_unresolved);

        aggregate.apply(Event::DockerAggregate(normalized(Err(
            "docker stats timed out".into(),
        ))));
        let cli_failed = aggregate.snapshot(&config);
        assert_eq!(cli_failed.resources, snapshot.resources);
        assert!(cli_failed.environment_summary.0[3].is_none());
        assert_eq!(
            cli_failed.environment_summary.0[1].unwrap().cpu_percent,
            None
        );
        assert!(cli_failed.cpu_overlap_unresolved);
        aggregate.apply(Event::DockerAggregate(normalized(Ok(empty_docker_stats()))));

        config.show_container_processes = false;
        let hidden = aggregate.snapshot(&config);
        assert_eq!(hidden.resources.len(), 1);
        assert_eq!(
            hidden.environment_summary.0[3],
            snapshot.environment_summary.0[3]
        );
        assert_eq!(hidden.tree.docker_groups[0].children.len(), 1);

        config.no_docker = true;
        let disabled = aggregate.snapshot(&config);
        assert_eq!(disabled.resources.len(), 1);
        assert_eq!(disabled.resources[0].environment, EnvironmentKind::Wsl);
        assert_eq!(
            disabled.resources[0].source.as_deref(),
            Some("docker-desktop")
        );

        config.no_docker = false;
        aggregate.apply(Event::ExtraWsl(normalized(Ok(ExtraWslUpdate {
            running_sources: BTreeSet::from(["docker-desktop".into()]),
            failures: BTreeMap::from([("docker-desktop".into(), "read failed".into())]),
            ..ExtraWslUpdate::default()
        }))));
        let stale = aggregate.snapshot(&config);
        assert_eq!(stale.tree.docker_groups.len(), 1);
        assert!(stale.environment_summary.0[3].is_none());
        aggregate.apply(Event::ExtraWsl(normalized(Ok(update(Vec::new())))));
        let ended = aggregate.snapshot(&config);
        assert!(ended.resources.is_empty());
        assert!(ended.tree.docker_groups.is_empty());
    }

    #[test]
    fn host_count_event_replaces_provisional_normalization_status() {
        let mut aggregate = Aggregate::new(&config());
        assert!(aggregate
            .snapshot(&config())
            .warnings
            .iter()
            .any(|warning| warning.contains("provisional")));
        aggregate.apply(Event::HostCpuCount(32));
        let snapshot = aggregate.snapshot(&config());
        assert_eq!(snapshot.host_logical_cpu_count, 32);
        assert!(!snapshot
            .warnings
            .iter()
            .any(|warning| warning.contains("provisional")));
    }

    #[test]
    fn authoritative_host_count_invalidates_and_rejects_old_scale_rows() {
        let mut aggregate = Aggregate::new(&config());
        let fallback = aggregate.host_cpu_count;
        let authoritative = fallback.saturating_add(1);
        let process = row(EnvironmentKind::Wsl, ResourceKind::Process, "old-scale");
        aggregate.apply(Event::Linux(Normalized::new(
            fallback,
            Ok(vec![process.clone()]),
        )));
        assert_eq!(aggregate.linux.len(), 1);

        aggregate.apply(Event::HostCpuCount(authoritative));
        assert!(aggregate.linux.is_empty());
        assert!(aggregate.pending.contains("current WSL"));

        aggregate.apply(Event::Linux(Normalized::new(
            fallback,
            Ok(vec![process.clone()]),
        )));
        assert!(aggregate.linux.is_empty());
        assert!(aggregate.pending.contains("current WSL"));

        aggregate.apply(Event::Linux(Normalized::new(
            authoritative,
            Ok(vec![process]),
        )));
        assert_eq!(aggregate.linux.len(), 1);
        assert!(!aggregate.pending.contains("current WSL"));
    }

    #[test]
    fn unchanged_authoritative_host_count_keeps_correctly_scaled_rows() {
        let mut aggregate = Aggregate::new(&config());
        let count = aggregate.host_cpu_count;
        aggregate.apply(Event::Linux(Normalized::new(
            count,
            Ok(vec![row(
                EnvironmentKind::Wsl,
                ResourceKind::Process,
                "same-scale",
            )]),
        )));
        aggregate.apply(Event::HostCpuCount(count));
        assert_eq!(aggregate.linux.len(), 1);
    }

    #[test]
    fn history_only_records_host_results_not_other_collectors_or_requeries() {
        let options = config();
        let mut aggregate = Aggregate::new(&options);
        aggregate.apply(Event::HostMemory(
            std::time::Instant::now(),
            Some(crate::model::HostMemory {
                total_bytes: 4096,
                available_bytes: 1024,
            }),
        ));
        aggregate.apply(Event::Windows(
            std::time::Instant::now(),
            Ok((vec![], 16, Some(50.0), None)),
        ));
        let mut snapshot = aggregate.snapshot(&options);
        let history = snapshot.host_history.clone();
        aggregate.apply(Event::WindowsMetadata(Ok(WindowsMetadata::new())));
        aggregate.apply(Event::Linux(normalized(Ok(vec![]))));
        aggregate.apply(Event::DockerAggregate(normalized(Ok(
            DockerUsage::default(),
        ))));
        for _ in 0..10 {
            snapshot.requery(&options.query());
            assert_eq!(snapshot.host_history, history);
            assert_eq!(aggregate.snapshot(&options).host_history, history);
        }
        aggregate.apply(Event::Windows(
            std::time::Instant::now(),
            Err("offline".into()),
        ));
        let failed = aggregate.snapshot(&options).host_history;
        assert_ne!(failed.cpu, history.cpu);
        assert_ne!(failed.memory, history.memory);
        let now = std::time::Instant::now();
        assert!(failed.cpu.sparkline(12, now, false).ends_with('!'));
        assert!(failed.memory.sparkline(12, now, false).ends_with('!'));
    }

    #[test]
    fn queued_windows_metrics_share_collection_slots_across_boundaries() {
        let mut options = config();
        options.interval = Duration::from_secs(1);
        let mut aggregate = Aggregate::new(&options);
        // Collection happened earlier; handling now is several slots late.
        // No sleeps or scheduler assumptions are needed to reproduce the bug.
        let origin = std::time::Instant::now() - Duration::from_secs(10);
        aggregate.host_history = crate::history::HostHistory::new(origin, options.interval);
        for (millis, used) in [(999, 50), (1001, 100)] {
            let captured_at = origin + Duration::from_millis(millis);
            aggregate.apply(Event::HostMemory(
                captured_at,
                Some(crate::model::HostMemory {
                    total_bytes: 100,
                    available_bytes: 100 - used,
                }),
            ));
            // A snapshot can be constructed between the two queued events.
            let _ = aggregate.snapshot(&options);
            aggregate.apply(Event::Windows(
                captured_at,
                Ok((vec![], 16, Some(used as f64), None)),
            ));
        }
        let at = origin + Duration::from_secs(3);
        for history in [&aggregate.host_history.cpu, &aggregate.host_history.memory] {
            let graph = history.sparkline(4, at, false);
            assert_eq!(graph.chars().next(), Some('▅'));
            assert!(graph.ends_with("███"));
        }
        aggregate.apply(Event::Windows(
            origin + Duration::from_secs(2),
            Err("offline".into()),
        ));
        for history in [&aggregate.host_history.cpu, &aggregate.host_history.memory] {
            assert_eq!(history.sparkline(4, at, false), "▅█!!");
        }
    }

    #[test]
    fn collector_cadence_accounts_for_fast_slow_and_overrunning_calls() {
        let interval = Duration::from_secs(3);
        for (elapsed, remaining) in [(0, 3000), (800, 2200), (2999, 1), (3000, 0), (10000, 0)] {
            assert_eq!(
                super::remaining_sample_delay(interval, Duration::from_millis(elapsed)),
                Duration::from_millis(remaining)
            );
        }
    }

    #[test]
    fn host_total_is_independent_of_rows_and_cleared_on_collection_failure() {
        let mut options = config();
        options.limit = 1;
        let mut aggregate = Aggregate::new(&options);
        let memory = crate::model::HostMemory {
            total_bytes: 4096,
            available_bytes: 1024,
        };
        aggregate.apply(Event::HostMemory(std::time::Instant::now(), Some(memory)));
        assert_eq!(aggregate.snapshot(&options).host_memory, Some(memory));
        assert_eq!(aggregate.snapshot(&options).host_cpu_percent, None);
        aggregate.apply(Event::Windows(
            std::time::Instant::now(),
            Ok((vec![], 16, Some(42.5), None)),
        ));
        let mut snapshot = aggregate.snapshot(&options);
        snapshot.requery(&options.query());
        assert_eq!(snapshot.host_cpu_percent, Some(42.5));
        aggregate.apply(Event::Windows(
            std::time::Instant::now(),
            Err("offline".into()),
        ));
        assert_eq!(aggregate.snapshot(&options).host_cpu_percent, None);
        assert_eq!(aggregate.snapshot(&options).host_memory, None);
        aggregate.apply(Event::Windows(
            std::time::Instant::now(),
            Ok((vec![], 16, None, None)),
        ));
        assert_eq!(aggregate.snapshot(&options).host_cpu_percent, None);
    }

    #[test]
    fn summary_is_unfiltered_and_clears_failed_collectors_without_confusing_empty_with_missing() {
        let mut options = config();
        options.limit = 1;
        options.hide_infra = true;
        let mut aggregate = Aggregate::new(&options);
        assert_eq!(
            aggregate.snapshot(&options).environment_summary.0,
            [None; 4]
        );
        aggregate.apply(Event::HostCpuCount(16));
        let first = row(EnvironmentKind::Wsl, ResourceKind::Process, "first");
        let infra = row(EnvironmentKind::Wsl, ResourceKind::Infra, "infra");
        let mut primary = Normalized::new(16, Ok(vec![first.clone(), infra.clone()]));
        primary.system_cpu = Some(80.0);
        aggregate.apply(Event::Linux(primary));
        aggregate.apply(Event::ExtraWsl(Normalized::new(
            16,
            Ok(ExtraWslUpdate::default()),
        )));
        aggregate.apply(Event::DockerAggregate(Normalized::new(
            16,
            Ok(empty_docker_stats()),
        )));
        let mut snapshot = aggregate.snapshot(&options);
        let expected = Some(80.0);
        assert_eq!(
            snapshot.environment_summary.0[1].unwrap().cpu_percent,
            expected
        );
        assert_eq!(
            snapshot.environment_summary.0[3],
            Some(crate::summary::Usage::default())
        );
        let mut query = options.query();
        query.sort.key = crate::query::SortKey::Memory;
        query.limit = 0;
        snapshot.requery(&query);
        assert_eq!(
            snapshot.environment_summary.0[1].unwrap().cpu_percent,
            expected
        );
        aggregate.apply(Event::Linux(Normalized::new(16, Err("offline".into()))));
        aggregate.apply(Event::DockerAggregate(Normalized::new(
            16,
            Err("offline".into()),
        )));
        let snapshot = aggregate.snapshot(&options);
        assert!(snapshot.environment_summary.0[1].is_none());
        assert!(snapshot.environment_summary.0[3].is_none());
        let mut empty = Normalized::new(16, Ok(vec![]));
        empty.system_cpu = Some(0.0);
        aggregate.apply(Event::Linux(empty));
        assert_eq!(
            aggregate.snapshot(&options).environment_summary.0[1],
            Some(crate::summary::Usage::default())
        );
    }

    #[test]
    fn docker_summary_requires_wsl_collection_even_before_any_buildkit_is_observed() {
        let mut options = config();
        options.no_wslc = true;
        let mut aggregate = Aggregate::new(&options);
        aggregate.apply(Event::HostCpuCount(16));
        aggregate.apply(Event::DockerAggregate(Normalized::new(
            16,
            Ok(empty_docker_stats()),
        )));
        let unavailable = |aggregate: &Aggregate| {
            let snapshot = aggregate.snapshot(&options);
            assert!(snapshot.environment_summary.0[3].is_none());
            assert!(snapshot.cpu_overlap_unresolved);
        };
        unavailable(&aggregate); // Primary and additional WSL have not sampled.
        let mut primary = Normalized::new(16, Ok(Vec::new()));
        primary.system_cpu = Some(20.0);
        aggregate.apply(Event::Linux(primary));
        unavailable(&aggregate);
        aggregate.apply(Event::ExtraWsl(Normalized::new(
            16,
            Ok(ExtraWslUpdate {
                running_sources: BTreeSet::from(["docker-desktop".into()]),
                ..Default::default()
            }),
        )));
        unavailable(&aggregate); // Initial baseline is not yet a CPU sample.
        aggregate.apply(Event::ExtraWsl(Normalized::new(
            16,
            Err("discovery failed".into()),
        )));
        unavailable(&aggregate);
        aggregate.apply(Event::ExtraWsl(Normalized::new(
            16,
            Ok(ExtraWslUpdate {
                running_sources: BTreeSet::from(["docker-desktop".into()]),
                failures: BTreeMap::from([("docker-desktop".into(), "read failed".into())]),
                ..Default::default()
            }),
        )));
        unavailable(&aggregate);
        aggregate.apply(Event::ExtraWsl(Normalized::new(
            16,
            Ok(ExtraWslUpdate {
                running_sources: BTreeSet::from(["docker-desktop".into()]),
                successful_sources: BTreeSet::from(["docker-desktop".into()]),
                ..Default::default()
            }),
        )));
        let complete = aggregate.snapshot(&options);
        assert_eq!(
            complete.environment_summary.0[3],
            Some(crate::summary::Usage::default())
        );
        assert!(!complete.cpu_overlap_unresolved);

        aggregate.apply(Event::DockerAggregate(Normalized::new(
            16,
            Err("timeout".into()),
        )));
        unavailable(&aggregate);
        aggregate.apply(Event::DockerAggregate(Normalized::new(
            16,
            Ok(DockerUsage::default()),
        )));
        unavailable(&aggregate); // Missing CLI/daemon is not a successful empty result.
        aggregate.apply(Event::DockerAggregate(Normalized::new(
            16,
            Ok(empty_docker_stats()),
        )));
        assert_eq!(
            aggregate.snapshot(&options).environment_summary.0[3],
            complete.environment_summary.0[3]
        );
        aggregate.apply(Event::Linux(Normalized::new(
            16,
            Err("primary failed".into()),
        )));
        unavailable(&aggregate);
    }

    #[test]
    fn docker_stats_failure_restores_wsl_rows_and_memory() {
        let mut options = config();
        options.wsl_only = true;
        options.show_container_processes = true;
        let mut aggregate = Aggregate::new(&options);
        let mut container = row(EnvironmentKind::Docker, ResourceKind::Container, "docker");
        container.memory_bytes = 3000;
        let mut process = row(EnvironmentKind::Wsl, ResourceKind::Process, "42");
        process.pid = Some(42);
        process.docker_container_ids = vec!["docker".into()];
        process.memory_bytes = 1000;
        aggregate.apply(Event::Linux(normalized(Ok(vec![process.clone()]))));
        let stats = || DockerUsage {
            available: true,
            resources: vec![ContainerProcessUsage {
                resource: container.clone(),
                processes: Vec::new(),
                details_failed: false,
                host_pids: Vec::new(),
            }],
            ..Default::default()
        };
        aggregate.apply(Event::DockerAggregate(normalized(Ok(stats()))));
        let available = aggregate.snapshot(&options);
        for text in [
            crate::render::flat(&available, crate::render::CpuScale::Host),
            crate::render::tree(&available, crate::render::CpuScale::Host),
        ] {
            assert!(text.contains("[wsl]"), "{text}");
        }
        assert_eq!(available.tree.docker_groups[0].children[0].pid, Some(42));
        assert!(available
            .pid_resources
            .iter()
            .any(|row| { row.environment == EnvironmentKind::Docker && row.pid == Some(42) }));
        assert_eq!(
            available.tree.docker_groups[0].children[0]
                .source
                .as_deref(),
            Some("wsl")
        );
        assert_eq!(
            available.environment_summary.0[1].unwrap().memory_bytes,
            Some(0)
        );
        assert_eq!(
            available.environment_summary.0[3].unwrap().memory_bytes,
            Some(3000)
        );

        aggregate.apply(Event::DockerAggregate(normalized(Err("offline".into()))));
        let failed = aggregate.snapshot(&options);
        assert_eq!(failed.resources, [process]);
        assert!(failed.tree.docker_groups.is_empty());
        assert_eq!(
            failed.environment_summary.0[1].unwrap().memory_bytes,
            Some(1000)
        );
        assert!(failed.environment_summary.0[3].is_none());

        aggregate.apply(Event::DockerAggregate(normalized(Ok(stats()))));
        assert_eq!(aggregate.snapshot(&options).resources, available.resources);
    }

    #[test]
    fn docker_summary_with_wsl_only_does_not_wait_for_disabled_sources() {
        let mut options = config();
        options.wsl_only = true;
        let mut aggregate = Aggregate::new(&options);
        aggregate.apply(Event::DockerAggregate(normalized(Ok(empty_docker_stats()))));
        assert!(aggregate.snapshot(&options).environment_summary.0[3].is_none());
        aggregate.apply(Event::Linux(normalized(Ok(Vec::new()))));
        let snapshot = aggregate.snapshot(&options);
        assert_eq!(
            snapshot.environment_summary.0[3],
            Some(crate::summary::Usage::default())
        );
        assert!(!snapshot.cpu_overlap_unresolved);
    }

    #[test]
    fn wslc_summary_distinguishes_empty_success_absence_and_failure() {
        let options = config();
        let mut aggregate = Aggregate::new(&options);
        aggregate.apply(Event::HostCpuCount(16));
        aggregate.apply(Event::WslcAggregate(Normalized::new(
            16,
            Ok(WslcUsage::default()),
        )));
        assert!(aggregate.snapshot(&options).environment_summary.0[2].is_none());

        aggregate.apply(Event::WslcAggregate(Normalized::new(
            16,
            Ok(WslcUsage {
                available: true,
                ..WslcUsage::default()
            }),
        )));
        assert_eq!(
            aggregate.snapshot(&options).environment_summary.0[2],
            Some(crate::summary::Usage::default())
        );

        aggregate.apply(Event::WslcAggregate(Normalized::new(
            16,
            Err("WSLC collector unavailable".into()),
        )));
        assert!(aggregate.snapshot(&options).environment_summary.0[2].is_none());
    }

    #[test]
    fn wsl_kernel_cpu_waits_for_authoritative_normalization() {
        let mut options = config();
        for changed in [false, true] {
            let mut aggregate = Aggregate::new(&options);
            let provisional = aggregate.host_cpu_count;
            let mut primary = Normalized::new(provisional, Ok(vec![]));
            primary.system_cpu = Some(85.0);
            aggregate.apply(Event::Linux(primary));
            assert!(aggregate.snapshot(&options).environment_summary.0[1].is_none());
            let authoritative = if changed {
                provisional + 1
            } else {
                provisional
            };
            aggregate.apply(Event::HostCpuCount(authoritative));
            let usage = aggregate.snapshot(&options).environment_summary.0[1];
            assert_eq!(
                usage.and_then(|usage| usage.cpu_percent),
                (!changed).then_some(85.0)
            );
            let mut fresh = Normalized::new(authoritative, Ok(vec![]));
            fresh.system_cpu = Some(70.0);
            aggregate.apply(Event::Linux(fresh));
            assert_eq!(
                aggregate.snapshot(&options).environment_summary.0[1]
                    .unwrap()
                    .cpu_percent,
                Some(70.0)
            );
        }
        options.wsl_only = true;
        let mut aggregate = Aggregate::new(&options);
        let mut primary = Normalized::new(aggregate.host_cpu_count, Ok(vec![]));
        primary.system_cpu = Some(85.0);
        aggregate.apply(Event::Linux(primary));
        assert_eq!(
            aggregate.snapshot(&options).environment_summary.0[1]
                .unwrap()
                .cpu_percent,
            Some(85.0)
        );
    }

    #[test]
    fn wsl_cpu_and_memory_recover_independently() {
        let options = config();
        let mut aggregate = Aggregate::new(&options);
        aggregate.apply(Event::HostCpuCount(16));
        let mut primary = Normalized::new(16, Ok(vec![]));
        primary.system_cpu = Some(85.0);
        aggregate.apply(Event::Linux(primary));
        aggregate.apply(Event::ExtraWsl(Normalized::new(16, Err("offline".into()))));
        let usage = aggregate.snapshot(&options).environment_summary.0[1].unwrap();
        assert_eq!(usage.cpu_percent, Some(85.0));
        assert_eq!(usage.memory_bytes, None);

        aggregate.apply(Event::ExtraWsl(Normalized::new(
            16,
            Ok(ExtraWslUpdate::default()),
        )));
        let process = row(EnvironmentKind::Wsl, ResourceKind::Process, "compiler");
        aggregate.apply(Event::Linux(Normalized::new(16, Ok(vec![process.clone()]))));
        let usage = aggregate.snapshot(&options).environment_summary.0[1].unwrap();
        assert_eq!(usage.cpu_percent, None);
        assert_eq!(usage.memory_bytes, Some(process.memory_bytes));

        let mut recovered = Normalized::new(16, Ok(vec![process.clone()]));
        recovered.system_cpu = Some(0.0);
        aggregate.apply(Event::Linux(recovered));
        let usage = aggregate.snapshot(&options).environment_summary.0[1].unwrap();
        assert_eq!(usage.cpu_percent, Some(0.0));
        assert_eq!(usage.memory_bytes, Some(process.memory_bytes));
    }

    #[test]
    fn additional_distros_do_not_add_kernel_cpu_and_old_normalization_is_rejected() {
        let options = config();
        let mut aggregate = Aggregate::new(&options);
        aggregate.apply(Event::HostCpuCount(16));
        let mut primary = Normalized::new(16, Ok(vec![]));
        primary.system_cpu = Some(85.0);
        aggregate.apply(Event::Linux(primary));
        let mut other = row(EnvironmentKind::Wsl, ResourceKind::Process, "compiler");
        other.source = Some("other".into());
        other.cpu_percent = 60.0;
        let mut extra = Normalized::new(
            16,
            Ok(ExtraWslUpdate {
                rows: vec![other.clone()],
                running_sources: ["other".into()].into(),
                successful_sources: ["other".into()].into(),
                failures: BTreeMap::new(),
            }),
        );
        extra.system_cpu = Some(85.0); // Even a second kernel sample must not be added.
        aggregate.apply(Event::ExtraWsl(extra));
        let summary = aggregate.snapshot(&options).environment_summary;
        assert_eq!(summary.0[1].unwrap().cpu_percent, Some(85.0));
        assert_eq!(summary.0[1].unwrap().memory_bytes, Some(other.memory_bytes));
        assert_eq!(aggregate.extra_wsl["other"][0].cpu_percent, 60.0);
        aggregate.apply(Event::HostCpuCount(32));
        let mut stale = Normalized::new(16, Ok(vec![]));
        stale.system_cpu = Some(85.0);
        aggregate.apply(Event::Linux(stale));
        assert!(aggregate.wsl_cpu_percent.is_none());
        assert!(aggregate.snapshot(&options).environment_summary.0[1].is_none());
    }

    #[test]
    fn windows_applications_are_ranked_once_while_pid_rows_remain_for_json() {
        let mut options = config();
        options.limit = 1;
        let mut aggregate = Aggregate::new(&options);
        let mut first = row(EnvironmentKind::Windows, ResourceKind::Process, "10");
        first.pid = Some(10);
        first.name = "chrome".into();
        first.cpu_percent = 3.0;
        let mut second = row(EnvironmentKind::Windows, ResourceKind::Process, "11");
        second.pid = Some(11);
        second.name = "chrome".into();
        second.cpu_percent = 2.0;
        aggregate.apply(Event::Windows(
            std::time::Instant::now(),
            Ok((vec![first, second], 16, None, None)),
        ));
        aggregate.apply(Event::WindowsMetadata(Ok(WindowsMetadata::new())));

        let snapshot = aggregate.snapshot(&options);
        assert_eq!(snapshot.resources.len(), 1);
        assert_eq!(snapshot.resources[0].kind, ResourceKind::Application);
        assert_eq!(snapshot.resources[0].name, "Chrome");
        assert_eq!(snapshot.resources[0].cpu_percent, 5.0);
        assert!(snapshot
            .pid_resources
            .iter()
            .all(|row| row.kind == ResourceKind::Process));
        assert_eq!(snapshot.tree.windows_applications[0].processes.len(), 2);
    }

    #[test]
    fn pid_only_streaming_output_preserves_windows_process_rows() {
        let mut options = config();
        options.collect_windows_applications = false;
        let mut aggregate = Aggregate::new(&options);
        let mut process = row(EnvironmentKind::Windows, ResourceKind::Process, "10");
        process.pid = Some(10);
        process.name = "chrome".into();
        aggregate.apply(Event::Windows(
            std::time::Instant::now(),
            Ok((vec![process], 16, None, None)),
        ));

        let snapshot = aggregate.snapshot(&options);
        assert_eq!(snapshot.resources.len(), 1);
        assert_eq!(snapshot.resources[0].kind, ResourceKind::Process);
        assert!(snapshot.tree.windows_applications.is_empty());
    }

    #[test]
    fn windows_metadata_error_retains_last_good_application_ownership() {
        let mut aggregate = Aggregate::new(&config());
        let mut teams = row(EnvironmentKind::Windows, ResourceKind::Process, "10");
        teams.pid = Some(10);
        teams.start_id = Some(10);
        teams.name = "ms-teams".into();
        let mut webview = row(EnvironmentKind::Windows, ResourceKind::Process, "11");
        webview.pid = Some(11);
        webview.start_id = Some(11);
        webview.name = "msedgewebview2".into();
        aggregate.apply(Event::Windows(
            std::time::Instant::now(),
            Ok((vec![teams, webview], 16, None, None)),
        ));
        aggregate.apply(Event::WindowsMetadata(Ok(WindowsMetadata::from([
            (
                10,
                WindowsProcessMetadata {
                    pid: 10,
                    parent_pid: 1,
                    name: "ms-teams.exe".into(),
                    start_id: 10,
                    executable_path: None,
                    command_line: None,
                },
            ),
            (
                11,
                WindowsProcessMetadata {
                    pid: 11,
                    parent_pid: 10,
                    name: "msedgewebview2.exe".into(),
                    start_id: 11,
                    executable_path: None,
                    command_line: None,
                },
            ),
        ]))));
        aggregate.apply(Event::WindowsMetadata(Err("metadata failed".into())));

        let snapshot = aggregate.snapshot(&config());
        let teams = snapshot
            .tree
            .windows_applications
            .iter()
            .find(|application| application.resource.name == "Teams")
            .unwrap();
        assert_eq!(teams.processes.len(), 2);
        assert!(snapshot
            .warnings
            .iter()
            .any(|warning| warning == "metadata failed"));
    }

    #[test]
    fn detail_workers_reuse_cache_only_on_the_same_cpu_scale() {
        let container = row(
            EnvironmentKind::WslContainer,
            ResourceKind::Container,
            "container",
        );
        let process = row(
            EnvironmentKind::WslContainer,
            ResourceKind::Process,
            "process",
        );
        let cached_wslc = Normalized::new(
            8,
            WslcUsage {
                available: true,
                cpu_probes: Vec::new(),
                resources: vec![container.clone()],
                process_resources: vec![ContainerProcessUsage {
                    resource: container.clone(),
                    processes: vec![process.clone()],
                    details_failed: false,
                    host_pids: Vec::new(),
                }],
                warnings: Vec::new(),
            },
        );
        let mut fresh_wslc = WslcUsage {
            resources: vec![container],
            ..WslcUsage::default()
        };
        reuse_wslc_processes(&mut fresh_wslc, Some(&cached_wslc), 16);
        assert!(fresh_wslc.process_resources.is_empty());

        let docker_container = row(EnvironmentKind::Docker, ResourceKind::Container, "docker");
        let cached_docker = Normalized::new(
            8,
            DockerUsage {
                available: true,
                cpu_probes: Vec::new(),
                resources: vec![ContainerProcessUsage {
                    resource: docker_container.clone(),
                    processes: vec![process],
                    details_failed: false,
                    host_pids: Vec::new(),
                }],
                warnings: Vec::new(),
            },
        );
        let mut fresh_docker = DockerUsage {
            available: true,
            cpu_probes: Vec::new(),
            resources: vec![ContainerProcessUsage {
                resource: docker_container,
                processes: Vec::new(),
                details_failed: false,
                host_pids: Vec::new(),
            }],
            warnings: Vec::new(),
        };
        reuse_docker_processes(&mut fresh_docker, Some(&cached_docker), 16);
        assert!(fresh_docker.resources[0].processes.is_empty());
    }

    #[test]
    fn aggregate_refresh_does_not_clear_detail_status() {
        let mut aggregate = Aggregate::new(&config());
        let container = row(
            EnvironmentKind::Docker,
            ResourceKind::Container,
            "container",
        );
        let usage = || DockerUsage {
            available: true,
            cpu_probes: Vec::new(),
            resources: vec![ContainerProcessUsage {
                resource: container.clone(),
                processes: Vec::new(),
                details_failed: false,
                host_pids: Vec::new(),
            }],
            warnings: Vec::new(),
        };
        aggregate.apply(Event::DockerAggregate(normalized(Ok(usage()))));
        let mut detail = usage();
        detail.warnings.push("Docker detail unavailable".into());
        aggregate.apply(Event::DockerDetails(normalized(detail)));
        aggregate.apply(Event::DockerAggregate(normalized(Ok(usage()))));
        assert!(aggregate
            .snapshot(&config())
            .warnings
            .iter()
            .any(|warning| warning == "Docker detail unavailable"));

        aggregate.apply(Event::DockerDetails(normalized(usage())));
        assert!(!aggregate
            .snapshot(&config())
            .warnings
            .iter()
            .any(|warning| warning == "Docker detail unavailable"));
    }

    #[test]
    fn docker_aggregate_refresh_preserves_last_process_details() {
        let mut aggregate = Aggregate::new(&config());
        let container = row(
            EnvironmentKind::Docker,
            ResourceKind::Container,
            "container",
        );
        let process = row(EnvironmentKind::Docker, ResourceKind::Process, "process");
        aggregate.apply(Event::DockerAggregate(normalized(Ok(DockerUsage {
            available: true,
            cpu_probes: Vec::new(),
            resources: vec![ContainerProcessUsage {
                resource: container.clone(),
                processes: Vec::new(),
                details_failed: false,
                host_pids: Vec::new(),
            }],
            warnings: Vec::new(),
        }))));
        aggregate.apply(Event::DockerDetails(normalized(DockerUsage {
            available: true,
            cpu_probes: Vec::new(),
            resources: vec![ContainerProcessUsage {
                resource: container.clone(),
                processes: vec![process],
                details_failed: false,
                host_pids: Vec::new(),
            }],
            warnings: Vec::new(),
        })));
        aggregate.apply(Event::DockerAggregate(normalized(Ok(DockerUsage {
            available: true,
            cpu_probes: Vec::new(),
            resources: vec![ContainerProcessUsage {
                resource: container,
                processes: Vec::new(),
                details_failed: false,
                host_pids: Vec::new(),
            }],
            warnings: Vec::new(),
        }))));
        assert_eq!(aggregate.docker.resources[0].processes.len(), 1);
    }

    #[test]
    fn stale_docker_details_do_not_roll_back_aggregate_or_clear_error() {
        let mut aggregate = Aggregate::new(&config());
        let mut current = row(
            EnvironmentKind::Docker,
            ResourceKind::Container,
            "container",
        );
        current.cpu_percent = 9.0;
        aggregate.apply(Event::DockerAggregate(normalized(Ok(DockerUsage {
            available: true,
            cpu_probes: Vec::new(),
            resources: vec![ContainerProcessUsage {
                resource: current,
                processes: Vec::new(),
                details_failed: false,
                host_pids: Vec::new(),
            }],
            warnings: Vec::new(),
        }))));
        aggregate.apply(Event::DockerAggregate(normalized(Err(
            "new aggregate error".into(),
        ))));

        let stale = row(
            EnvironmentKind::Docker,
            ResourceKind::Container,
            "container",
        );
        let detail = row(EnvironmentKind::Docker, ResourceKind::Process, "process");
        aggregate.apply(Event::DockerDetails(normalized(DockerUsage {
            available: true,
            cpu_probes: Vec::new(),
            resources: vec![ContainerProcessUsage {
                resource: stale,
                processes: vec![detail],
                details_failed: false,
                host_pids: Vec::new(),
            }],
            warnings: Vec::new(),
        })));

        assert_eq!(aggregate.docker.resources[0].resource.cpu_percent, 9.0);
        assert_eq!(aggregate.docker.resources[0].processes.len(), 1);
        assert_eq!(
            aggregate.errors.get("Docker").unwrap(),
            "new aggregate error"
        );
    }

    #[test]
    fn wslc_details_always_use_the_latest_aggregate_resource() {
        let mut aggregate = Aggregate::new(&config());
        let mut current = row(
            EnvironmentKind::WslContainer,
            ResourceKind::Container,
            "container",
        );
        current.cpu_percent = 9.0;
        aggregate.apply(Event::WslcAggregate(normalized(Ok(WslcUsage {
            available: true,
            cpu_probes: Vec::new(),
            resources: vec![current],
            process_resources: Vec::new(),
            warnings: Vec::new(),
        }))));

        let stale = row(
            EnvironmentKind::WslContainer,
            ResourceKind::Container,
            "container",
        );
        let process = row(
            EnvironmentKind::WslContainer,
            ResourceKind::Process,
            "process",
        );
        aggregate.apply(Event::WslcDetails(normalized(WslcUsage {
            available: true,
            cpu_probes: Vec::new(),
            resources: vec![stale.clone()],
            process_resources: vec![ContainerProcessUsage {
                resource: stale,
                processes: vec![process],
                details_failed: false,
                host_pids: Vec::new(),
            }],
            warnings: Vec::new(),
        })));
        assert_eq!(
            aggregate.wslc.process_resources[0].resource.cpu_percent,
            9.0
        );

        let mut newer = row(
            EnvironmentKind::WslContainer,
            ResourceKind::Container,
            "container",
        );
        newer.cpu_percent = 12.0;
        aggregate.apply(Event::WslcAggregate(normalized(Ok(WslcUsage {
            available: true,
            cpu_probes: Vec::new(),
            resources: vec![newer],
            process_resources: Vec::new(),
            warnings: Vec::new(),
        }))));
        assert_eq!(
            aggregate.wslc.process_resources[0].resource.cpu_percent,
            12.0
        );
        assert_eq!(aggregate.wslc.process_resources[0].processes.len(), 1);
    }
}
