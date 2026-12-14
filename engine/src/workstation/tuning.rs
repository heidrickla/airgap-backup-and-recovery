use std::fs;
use std::time::{Duration, Instant};

const CPU_LIMIT: f64 = 90.0;
const CPU_SAMPLE_INTERVAL: Duration = Duration::from_secs(5);
const PROBE_BATCHES: u8 = 3;
const PROBE_SECONDS: f64 = 6.0;
const PROBE_GAIN: f64 = 1.10;
const THROUGHPUT_DROP: f64 = 0.75;
const DOWNSHIFT_RATE: f64 = 0.95;
const MEMORY_STALL_HOLD: Duration = Duration::from_secs(15);
const PRESSURE_RECOVERY: Duration = Duration::from_secs(30);
const TRIAL_RECOVERY: Duration = Duration::from_secs(60);
const CPU_PROBE_LIMIT: f64 = 75.0;

#[derive(Clone, Copy)]
pub(super) enum UploadMode {
    Auto,
    Fixed(usize),
}

#[derive(Clone, Copy, Default)]
struct HostSample {
    cpu: Option<(u64, u64)>,
    net: Option<NetworkCounters>,
    low_memory: bool,
    memory_stall: bool,
    io_pressure: bool,
}

#[derive(Clone, Copy, Default)]
pub(super) struct Load {
    cpu_busy: Option<f64>,
    low_memory: bool,
    memory_stall: bool,
    io_pressure: bool,
    network_bytes: Option<u64>,
}

impl Load {
    fn cpu_at_limit(self) -> bool {
        self.cpu_busy.is_some_and(|busy| busy >= CPU_LIMIT)
    }

    fn can_add_worker(self) -> bool {
        self.cpu_busy.is_some_and(|busy| busy < CPU_PROBE_LIMIT)
    }
}

impl HostSample {
    fn capture(network: bool) -> Self {
        let mem = fs::read_to_string("/proc/meminfo").ok();
        let low_memory = mem.as_deref().and_then(|text| {
            let total = mem_counter(text, "MemTotal:")?;
            let available = mem_counter(text, "MemAvailable:")?;
            Some(available < (total / 20).min(1024 * 1024))
        });
        Self {
            cpu: fs::read_to_string("/proc/stat")
                .ok()
                .as_deref()
                .and_then(cpu_counters),
            net: network.then(network_counters).flatten(),
            low_memory: low_memory.unwrap_or(false),
            memory_stall: pressure("memory", "full", 1.0),
            io_pressure: pressure("io", "some", 20.0),
        }
    }

    fn load_since(self, earlier: Self) -> Load {
        let cpu_busy =
            self.cpu
                .zip(earlier.cpu)
                .and_then(|((total, idle), (old_total, old_idle))| {
                    let total = total.checked_sub(old_total)?;
                    let idle = idle.checked_sub(old_idle)?;
                    (total > 0 && idle <= total)
                        .then(|| 100.0 * (total - idle) as f64 / total as f64)
                });
        Load {
            cpu_busy,
            low_memory: self.low_memory,
            memory_stall: self.memory_stall,
            io_pressure: self.io_pressure,
            network_bytes: self
                .net
                .zip(earlier.net)
                .and_then(|(new, old)| new.bytes_since(old)),
        }
    }
}

fn cpu_counters(text: &str) -> Option<(u64, u64)> {
    let mut words = text.lines().next()?.split_whitespace();
    (words.next()? == "cpu").then_some(())?;
    let mut total = 0;
    let mut idle = 0;
    for (index, word) in words.take(8).enumerate() {
        let value: u64 = word.parse().ok()?;
        total += value;
        if index == 3 || index == 4 {
            idle += value;
        }
    }
    (total > 0).then_some((total, idle))
}

fn mem_counter(text: &str, key: &str) -> Option<u64> {
    text.lines()
        .find_map(|line| line.strip_prefix(key))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

fn pressure(resource: &str, kind: &str, limit: f64) -> bool {
    fs::read_to_string(format!("/proc/pressure/{resource}"))
        .ok()
        .and_then(|contents| {
            contents
                .lines()
                .find_map(|line| line.strip_prefix(kind))?
                .split_whitespace()
                .find_map(|field| field.strip_prefix("avg10="))?
                .parse::<f64>()
                .ok()
        })
        .is_some_and(|avg| avg > limit)
}

#[derive(Clone, Copy)]
struct NetworkCounters {
    interface: u32,
    bytes: u64,
}

impl NetworkCounters {
    fn bytes_since(self, previous: Self) -> Option<u64> {
        (self.interface == previous.interface).then_some(())?;
        self.bytes.checked_sub(previous.bytes)
    }
}

fn default_interface(routes: &str) -> Option<&str> {
    routes
        .lines()
        .skip(1)
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let interface = words.next()?;
            let route = words.next()?;
            let flags = u32::from_str_radix(words.nth(1)?, 16).ok()?;
            let metric = words.nth(2)?.parse::<u32>().ok()?;
            (route == "00000000" && flags & 1 != 0).then_some((metric, interface))
        })
        .min_by_key(|&(metric, _)| metric)
        .map(|(_, interface)| interface)
}

fn network_counters() -> Option<NetworkCounters> {
    let routes = fs::read_to_string("/proc/net/route").ok()?;
    let interface = default_interface(&routes)?;
    let metric = |name| fs::read_to_string(format!("/sys/class/net/{interface}/{name}")).ok();
    let rx: u64 = metric("statistics/rx_bytes")?.trim().parse().ok()?;
    let tx: u64 = metric("statistics/tx_bytes")?.trim().parse().ok()?;
    Some(NetworkCounters {
        interface: metric("ifindex")?.trim().parse().ok()?,
        bytes: rx.checked_add(tx)?,
    })
}

pub(super) struct CpuBudget {
    cap: usize,
    workers: usize,
    sample: Option<(Instant, HostSample)>,
}

impl CpuBudget {
    pub fn new(cap: usize) -> Self {
        Self {
            cap,
            workers: cap,
            sample: None,
        }
    }

    pub fn current(&mut self) -> usize {
        let now = Instant::now();
        if self
            .sample
            .is_some_and(|(at, _)| now.duration_since(at) < CPU_SAMPLE_INTERVAL)
        {
            return self.workers;
        }
        let sample = HostSample::capture(false);
        if let Some((_, previous)) = self.sample {
            self.observe(sample.load_since(previous));
        }
        self.sample = Some((now, sample));
        self.workers
    }

    fn observe(&mut self, load: Load) {
        if load.cpu_at_limit() || load.low_memory || load.memory_stall || load.io_pressure {
            self.workers = (self.workers / 2).max(1);
        } else if load.can_add_worker() {
            self.workers = (self.workers + 1).min(self.cap);
        }
    }
}

pub(super) struct UploadSample {
    start: Instant,
    host: HostSample,
    retries: u64,
}

pub(super) struct UploadBudget {
    mode: UploadMode,
    workers: usize,
    window: Window,
    trial: Option<Trial>,
    last_rate: Option<f64>,
    probe_after: Option<Instant>,
    memory_stall_since: Option<Instant>,
    last_blocker: Option<&'static str>,
}

struct Trial {
    previous_workers: usize,
    previous_rate: f64,
    minimum_rate: f64,
}

#[derive(Default)]
struct Window {
    batches: u8,
    seconds: f64,
    bytes: u64,
}

impl UploadBudget {
    pub fn new(mode: UploadMode) -> Self {
        Self {
            mode,
            workers: match mode {
                UploadMode::Auto => 2,
                UploadMode::Fixed(count) => count,
            },
            window: Window::default(),
            trial: None,
            last_rate: None,
            probe_after: None,
            memory_stall_since: None,
            last_blocker: None,
        }
    }

    pub fn current(&self) -> usize {
        self.workers
    }

    pub fn start(&self, retries: u64) -> Option<UploadSample> {
        matches!(self.mode, UploadMode::Auto).then(|| UploadSample {
            host: HostSample::capture(true),
            start: Instant::now(),
            retries,
        })
    }

    pub fn finish(
        &mut self,
        sample: UploadSample,
        bytes: u64,
        retries: u64,
    ) -> Option<&'static str> {
        let load = HostSample::capture(true).load_since(sample.host);
        let now = Instant::now();
        let seconds = now.duration_since(sample.start).as_secs_f64();
        self.observe(now, seconds, bytes, retries != sample.retries, load)
    }

    fn observe(
        &mut self,
        now: Instant,
        seconds: f64,
        bytes: u64,
        retried: bool,
        load: Load,
    ) -> Option<&'static str> {
        let other_traffic = load.network_bytes.is_some_and(|wire| {
            let other = wire.saturating_sub(bytes.saturating_mul(2));
            other > bytes && other as f64 > (4 << 20) as f64 * seconds
        });
        let sustained_memory_stall = if load.memory_stall {
            now.duration_since(*self.memory_stall_since.get_or_insert(now)) >= MEMORY_STALL_HOLD
        } else {
            self.memory_stall_since = None;
            false
        };
        let blocker = if retried {
            Some("storage request retried")
        } else if load.cpu_at_limit() {
            Some("host CPU at or above 90%")
        } else if load.low_memory {
            Some("low available host memory")
        } else if load.io_pressure {
            Some("host I/O pressure")
        } else if sustained_memory_stall {
            Some("sustained host memory stalls")
        } else if other_traffic {
            Some("competing traffic")
        } else {
            None
        };
        if let Some(reason) = blocker {
            self.window = Window::default();
            self.trial = None;
            self.last_rate = None;
            self.probe_after = self.probe_after.max(Some(now + PRESSURE_RECOVERY));
            let announce = self.workers > 1 || self.last_blocker != blocker;
            self.last_blocker = blocker;
            self.workers = self.workers.saturating_sub(1).max(1);
            return announce.then_some(reason);
        }
        // Exclude a brief stall from throughput comparisons without resetting recovery.
        if load.memory_stall {
            return None;
        }
        self.last_blocker = None;
        self.window.batches = self.window.batches.saturating_add(1);
        self.window.seconds += seconds;
        self.window.bytes += bytes;
        if self.window.batches < PROBE_BATCHES
            || self.window.seconds < PROBE_SECONDS
            || self.probe_after.is_some_and(|at| now < at)
        {
            return None;
        }
        let window = std::mem::take(&mut self.window);
        let rate = window.bytes as f64 / window.seconds;
        let last_rate = self.last_rate.replace(rate);
        if let Some(trial) = self.trial.take() {
            if rate < trial.minimum_rate {
                self.workers = trial.previous_workers;
                self.last_rate = Some(trial.previous_rate);
                self.probe_after = Some(now + TRIAL_RECOVERY);
                return Some("trial concurrency did not improve verified throughput");
            }
        } else if self.workers > 1
            && last_rate.is_some_and(|previous| rate < previous * THROUGHPUT_DROP)
        {
            self.trial = Some(Trial {
                previous_workers: self.workers,
                previous_rate: rate,
                minimum_rate: rate * DOWNSHIFT_RATE,
            });
            self.workers -= 1;
            return Some("measuring lower concurrency after throughput fell");
        } else if self.workers < super::txn::MAX_UPLOAD_JOBS && load.can_add_worker() {
            self.trial = Some(Trial {
                previous_workers: self.workers,
                previous_rate: rate,
                minimum_rate: rate * PROBE_GAIN,
            });
            self.workers += 1;
            return Some("measuring additional upload concurrency");
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLEAN: Load = Load {
        cpu_busy: Some(20.0),
        low_memory: false,
        memory_stall: false,
        io_pressure: false,
        network_bytes: None,
    };
    const MIB: u64 = 1 << 20;

    struct Timeline {
        tuner: UploadBudget,
        now: Instant,
    }

    impl Timeline {
        fn new() -> Self {
            Self {
                tuner: UploadBudget::new(UploadMode::Auto),
                now: Instant::now(),
            }
        }

        fn sample(
            &mut self,
            seconds: u64,
            mib: u64,
            retried: bool,
            load: Load,
        ) -> Option<&'static str> {
            self.now += Duration::from_secs(seconds);
            self.tuner
                .observe(self.now, seconds as f64, mib * MIB, retried, load)
        }

        fn window(&mut self, mib: u64) -> Option<&'static str> {
            for _ in 1..PROBE_BATCHES {
                assert!(self.sample(2, mib, false, CLEAN).is_none());
            }
            self.sample(2, mib, false, CLEAN)
        }

        fn workers(&self) -> usize {
            self.tuner.current()
        }
    }

    #[test]
    fn probes_faster_workers_and_reverts_the_insufficient_gain() {
        let mut run = Timeline::new();
        assert_eq!(run.workers(), 2);
        assert!(run.window(16).is_some());
        assert_eq!(run.workers(), 3);
        assert!(run.window(26).is_none());
        assert_eq!(run.workers(), 3);
        assert!(run.window(26).is_some());
        assert_eq!(run.workers(), 4);
        assert_eq!(
            run.window(27),
            Some("trial concurrency did not improve verified throughput")
        );
        assert_eq!(run.workers(), 3);
        for _ in 1..TRIAL_RECOVERY.as_secs() / 6 {
            assert!(run.window(26).is_none());
        }
        assert!(run.window(26).is_some());
        assert_eq!(run.workers(), 4);
    }

    #[test]
    fn upload_trial_accepts_the_exact_minimum_verified_rate() {
        let mut run = Timeline::new();
        assert_eq!(
            run.window(20),
            Some("measuring additional upload concurrency")
        );
        assert_eq!(run.workers(), 3);
        // Each batch takes two seconds, making the baseline 10 MiB/s and the trial 11 MiB/s.
        assert_eq!(run.window(22), None);
        assert_eq!(run.workers(), 3);
    }

    #[test]
    fn falling_throughput_cannot_remove_the_last_upload_worker() {
        let mut run = Timeline::new();
        assert_eq!(
            run.sample(2, 16, true, CLEAN),
            Some("storage request retried")
        );
        assert_eq!(run.workers(), 1);
        let busy = Load {
            cpu_busy: Some(80.0),
            ..CLEAN
        };
        // The first window establishes 8 MiB/s after cooldown. The second falls to 2 MiB/s.
        for mib in [80, 20] {
            for _ in 0..PROBE_BATCHES {
                assert_eq!(run.sample(10, mib, false, busy), None);
            }
            assert_eq!(run.workers(), 1);
        }
    }

    #[test]
    fn upload_limits_apply_at_once_and_fixed_jobs_still_bypass_autotuning() {
        for (load, retried, reason) in [
            (CLEAN, true, "storage request retried"),
            (
                Load {
                    cpu_busy: Some(90.0),
                    ..CLEAN
                },
                false,
                "host CPU at or above 90%",
            ),
            (
                Load {
                    memory_stall: true,
                    low_memory: true,
                    ..CLEAN
                },
                false,
                "low available host memory",
            ),
            (
                Load {
                    memory_stall: true,
                    io_pressure: true,
                    ..CLEAN
                },
                false,
                "host I/O pressure",
            ),
            (
                Load {
                    network_bytes: Some(64 * MIB),
                    ..CLEAN
                },
                false,
                "competing traffic",
            ),
        ] {
            let mut run = Timeline::new();
            assert_eq!(run.sample(2, 16, retried, load), Some(reason));
            assert_eq!(run.workers(), 1);
            assert!(run.sample(2, 16, retried, load).is_none());
            assert_eq!(run.workers(), 1);
        }
        let fixed = UploadBudget::new(UploadMode::Fixed(4));
        assert!(fixed.start(0).is_none());
        assert_eq!(fixed.current(), 4);
    }

    #[test]
    fn repeated_limits_report_each_worker_reduction_and_each_new_reason() {
        let mut run = Timeline::new();
        assert!(run.window(16).is_some());
        assert_eq!(run.workers(), 3);
        assert_eq!(
            run.sample(2, 16, true, CLEAN),
            Some("storage request retried")
        );
        assert_eq!(run.workers(), 2);
        assert_eq!(
            run.sample(2, 16, true, CLEAN),
            Some("storage request retried")
        );
        assert_eq!(run.workers(), 1);
        assert!(run.sample(2, 16, true, CLEAN).is_none());

        let low_memory = Load {
            low_memory: true,
            ..CLEAN
        };
        assert_eq!(
            run.sample(2, 16, false, low_memory),
            Some("low available host memory")
        );
        assert_eq!(run.workers(), 1);
        assert!(run.sample(2, 16, false, low_memory).is_none());
    }

    #[test]
    fn competing_traffic_must_exceed_both_thresholds() {
        for (seconds, wire_mib) in [(2, 48), (5, 52)] {
            let mut run = Timeline::new();
            let load = Load {
                network_bytes: Some(wire_mib * MIB),
                ..CLEAN
            };
            assert!(run.sample(seconds, 16, false, load).is_none());
            assert_eq!(run.workers(), 2);
        }
        let mut run = Timeline::new();
        let load = Load {
            network_bytes: Some(53 * MIB),
            ..CLEAN
        };
        assert_eq!(run.sample(5, 16, false, load), Some("competing traffic"));
        assert_eq!(run.workers(), 1);
    }

    #[test]
    fn short_and_separated_memory_stalls_do_not_reduce_upload_workers() {
        let mut run = Timeline::new();
        let brief = Load {
            memory_stall: true,
            ..CLEAN
        };
        assert!(run.sample(5, 16, false, brief).is_none());
        assert!(run.sample(5, 16, false, CLEAN).is_none());
        assert!(run.sample(10, 16, false, brief).is_none());
        assert_eq!(run.workers(), 2);
        assert!(run.sample(5, 16, false, CLEAN).is_none());
        assert_eq!(
            run.sample(5, 16, false, CLEAN),
            Some("measuring additional upload concurrency")
        );
        assert_eq!(run.workers(), 3);
    }

    #[test]
    fn sustained_stalls_back_off_and_the_first_clean_sample_after_thirty_seconds_can_probe() {
        let mut run = Timeline::new();
        let stalled = Load {
            memory_stall: true,
            ..CLEAN
        };
        assert!(run.sample(5, 16, false, stalled).is_none());
        assert!(run.sample(14, 16, false, stalled).is_none());
        assert_eq!(run.workers(), 2);
        assert_eq!(
            run.sample(1, 16, false, stalled),
            Some("sustained host memory stalls")
        );
        assert_eq!(run.workers(), 1);
        assert!(run.sample(1, 16, false, stalled).is_none());
        for seconds in [9, 10, 10] {
            assert!(run.sample(seconds, 16, false, CLEAN).is_none());
        }
        assert_eq!(run.workers(), 1);
        assert!(run.sample(1, 16, false, stalled).is_none());
        assert_eq!(run.workers(), 1);
        assert_eq!(
            run.sample(1, 16, false, CLEAN),
            Some("measuring additional upload concurrency")
        );
        assert_eq!(run.workers(), 2);
    }

    #[test]
    fn recovery_does_not_add_upload_workers_without_cpu_headroom() {
        for cpu_busy in [None, Some(CPU_PROBE_LIMIT), Some(CPU_LIMIT - 0.1)] {
            let mut run = Timeline::new();
            for _ in 0..4 {
                assert!(
                    run.sample(10, 32, false, Load { cpu_busy, ..CLEAN })
                        .is_none()
                );
            }
            assert_eq!(run.workers(), 2);
        }
    }

    #[test]
    fn local_pressure_reduces_cpu_workers_within_the_existing_cap() {
        let mut tuner = CpuBudget::new(12);
        tuner.observe(Load {
            cpu_busy: Some(91.0),
            ..CLEAN
        });
        assert_eq!(tuner.workers, 6);
        tuner.observe(Load {
            io_pressure: true,
            ..CLEAN
        });
        assert_eq!(tuner.workers, 3);
        tuner.observe(Load {
            memory_stall: true,
            ..CLEAN
        });
        assert_eq!(tuner.workers, 1);
        for _ in 0..15 {
            tuner.observe(CLEAN);
        }
        assert_eq!(tuner.workers, 12);
    }

    #[test]
    fn retests_concurrency_when_the_upstream_capacity_falls() {
        let mut run = Timeline::new();
        assert!(run.window(16).is_some());
        assert!(run.window(24).is_none());
        assert!(run.window(24).is_some());
        assert!(run.window(30).is_none());
        assert_eq!(run.workers(), 4);
        assert!(
            run.window(30).is_none(),
            "steady throughput at the upload limit"
        );
        assert_eq!(run.workers(), 4);
        assert_eq!(
            run.window(12),
            Some("measuring lower concurrency after throughput fell")
        );
        assert_eq!(run.workers(), 3);
        assert!(run.window(12).is_none());
        assert_eq!(run.workers(), 3);
    }

    #[test]
    fn readings_choose_the_lowest_metric_and_count_only_present_cpu_fields() {
        let routes = concat!(
            "Iface Destination Gateway Flags RefCnt Use Metric Mask\n",
            "eth2 00000000 XXXXXXXX 0000 0 0 1 00000000\n",
            "tun0 00000000 XXXXXXXX 0003 0 0 50 00000000\n",
            "eth1 00000000 XXXXXXXX 0003 0 0 10 00000000\n",
            "eth0 CCCCCCCC XXXXXXXX 0003 0 0 1 00000000\n",
        );
        assert_eq!(default_interface(routes), Some("eth1"));
        assert_eq!(
            cpu_counters("cpu 8 1 1 10 3 2 2 3 8 1\ncpu0 0"),
            Some((30, 13))
        );
        let before = HostSample {
            cpu: Some((100, 20)),
            ..HostSample::default()
        };
        let after = HostSample {
            cpu: Some((200, 25)),
            ..HostSample::default()
        };
        assert_eq!(after.load_since(before).cpu_busy, Some(95.0));
    }
}
