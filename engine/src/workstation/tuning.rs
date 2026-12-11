use std::fs;
use std::time::{Duration, Instant};

const CPU_LIMIT: f64 = 90.0;
const CPU_SAMPLE_INTERVAL: Duration = Duration::from_secs(5);
const PROBE_BATCHES: u8 = 3;
const PROBE_SECONDS: f64 = 6.0;
const PROBE_GAIN: f64 = 1.10;
const THROUGHPUT_DROP: f64 = 0.75;
const DOWNSHIFT_RATE: f64 = 0.95;
const MAX_COOLDOWN: u8 = 6;

#[derive(Clone, Copy)]
pub(super) enum UploadMode {
    Auto,
    Fixed(usize),
}

#[derive(Clone, Copy, Default)]
struct HostSample {
    cpu: Option<(u64, u64)>,
    net: Option<NetworkCounters>,
    memory_pressure: bool,
    io_pressure: bool,
}

#[derive(Clone, Copy, Default)]
pub(super) struct Load {
    cpu_busy: Option<f64>,
    memory_pressure: bool,
    io_pressure: bool,
    network_bytes: Option<u64>,
}

impl Load {
    fn constrained(self) -> bool {
        self.cpu_busy.is_some_and(|busy| busy >= CPU_LIMIT)
            || self.memory_pressure
            || self.io_pressure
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
            memory_pressure: low_memory.unwrap_or(false) || pressure("memory", "full", 1.0),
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
            memory_pressure: self.memory_pressure,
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
        if load.constrained() {
            self.workers = (self.workers / 2).max(1);
        } else if load.cpu_busy.is_some_and(|busy| busy < 75.0) {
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
    cooldown: u8,
}

struct Trial {
    previous_workers: usize,
    previous_rate: f64,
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
            cooldown: 0,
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
        let seconds = sample.start.elapsed().as_secs_f64();
        let load = HostSample::capture(true).load_since(sample.host);
        self.observe(seconds, bytes, retries != sample.retries, load)
    }

    fn observe(
        &mut self,
        seconds: f64,
        bytes: u64,
        retried: bool,
        load: Load,
    ) -> Option<&'static str> {
        let other_traffic = load.network_bytes.is_some_and(|wire| {
            let other = wire.saturating_sub(bytes.saturating_mul(2));
            other > bytes && other as f64 > (4 << 20) as f64 * seconds
        });
        if retried || load.constrained() || other_traffic {
            self.window = Window::default();
            self.trial = None;
            self.last_rate = None;
            self.cooldown = MAX_COOLDOWN;
            if self.workers == 1 {
                return None;
            }
            self.workers -= 1;
            return Some(if retried {
                "storage request retried"
            } else if other_traffic {
                "competing traffic"
            } else {
                "host resource pressure"
            });
        }
        self.window.batches = self.window.batches.saturating_add(1);
        self.window.seconds += seconds;
        self.window.bytes += bytes;
        if self.window.batches < PROBE_BATCHES || self.window.seconds < PROBE_SECONDS {
            return None;
        }
        let window = std::mem::take(&mut self.window);
        let rate = window.bytes as f64 / window.seconds;
        let last_rate = self.last_rate.replace(rate);
        if let Some(trial) = self.trial.take() {
            let increasing = self.workers > trial.previous_workers;
            let target = if increasing {
                PROBE_GAIN
            } else {
                DOWNSHIFT_RATE
            };
            if rate < trial.previous_rate * target {
                self.workers = trial.previous_workers;
                self.last_rate = Some(trial.previous_rate);
                self.cooldown = MAX_COOLDOWN;
                return Some("trial concurrency did not improve verified throughput");
            }
        } else if self.cooldown > 0 {
            self.cooldown -= 1;
        } else if self.workers > 1
            && last_rate.is_some_and(|previous| rate < previous * THROUGHPUT_DROP)
        {
            self.trial = Some(Trial {
                previous_workers: self.workers,
                previous_rate: rate,
            });
            self.workers -= 1;
            return Some("measuring lower concurrency after throughput fell");
        } else if self.workers < super::txn::MAX_UPLOAD_JOBS {
            self.trial = Some(Trial {
                previous_workers: self.workers,
                previous_rate: rate,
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

    fn window(tuner: &mut UploadBudget, bytes: u64, load: Load) -> Option<&'static str> {
        for _ in 1..PROBE_BATCHES {
            assert!(tuner.observe(2.0, bytes, false, load).is_none());
        }
        tuner.observe(2.0, bytes, false, load)
    }

    #[test]
    fn probes_faster_workers_and_reverts_the_insufficient_gain() {
        let mut tuner = UploadBudget::new(UploadMode::Auto);
        assert_eq!(tuner.current(), 2);
        assert!(window(&mut tuner, 16 << 20, Load::default()).is_some());
        assert_eq!(tuner.current(), 3);
        assert!(window(&mut tuner, 26 << 20, Load::default()).is_none());
        assert_eq!(tuner.current(), 3);
        assert!(window(&mut tuner, 26 << 20, Load::default()).is_some());
        assert_eq!(tuner.current(), 4);
        assert!(window(&mut tuner, 27 << 20, Load::default()).is_some());
        assert_eq!(tuner.current(), 3);
        for _ in 0..MAX_COOLDOWN {
            assert!(window(&mut tuner, 26 << 20, Load::default()).is_none());
        }
        assert!(window(&mut tuner, 26 << 20, Load::default()).is_some());
        assert_eq!(tuner.current(), 4);
    }

    #[test]
    fn backs_off_on_provider_retries_and_competing_network_traffic() {
        let mut tuner = UploadBudget::new(UploadMode::Auto);
        assert!(window(&mut tuner, 16 << 20, Load::default()).is_some());
        assert_eq!(
            tuner.observe(2.0, 24 << 20, true, Load::default()),
            Some("storage request retried")
        );
        assert_eq!(tuner.current(), 2);
        let busy_network = Load {
            network_bytes: Some(64 << 20),
            ..Load::default()
        };
        assert_eq!(
            tuner.observe(2.0, 16 << 20, false, busy_network),
            Some("competing traffic")
        );
        assert_eq!(tuner.current(), 1);
        assert!(tuner.observe(2.0, 16 << 20, false, busy_network).is_none());
        assert_eq!(tuner.current(), 1);
        let fixed = UploadBudget::new(UploadMode::Fixed(4));
        assert!(fixed.start(0).is_none());
        assert_eq!(fixed.current(), 4);
    }

    #[test]
    fn local_pressure_reduces_cpu_workers_within_the_existing_cap() {
        let mut tuner = CpuBudget::new(12);
        tuner.observe(Load {
            cpu_busy: Some(91.0),
            ..Load::default()
        });
        assert_eq!(tuner.workers, 6);
        tuner.observe(Load {
            io_pressure: true,
            ..Load::default()
        });
        assert_eq!(tuner.workers, 3);
        tuner.observe(Load {
            memory_pressure: true,
            ..Load::default()
        });
        assert_eq!(tuner.workers, 1);
        for _ in 0..15 {
            tuner.observe(Load {
                cpu_busy: Some(50.0),
                ..Load::default()
            });
        }
        assert_eq!(tuner.workers, 12);
    }

    #[test]
    fn retests_concurrency_when_the_upstream_capacity_falls() {
        let mut tuner = UploadBudget::new(UploadMode::Auto);
        let clean = Load::default();
        assert!(window(&mut tuner, 16 << 20, clean).is_some());
        assert!(window(&mut tuner, 24 << 20, clean).is_none());
        assert!(window(&mut tuner, 24 << 20, clean).is_some());
        assert!(window(&mut tuner, 30 << 20, clean).is_none());
        assert_eq!(tuner.current(), 4);
        assert_eq!(
            window(&mut tuner, 12 << 20, clean),
            Some("measuring lower concurrency after throughput fell")
        );
        assert_eq!(tuner.current(), 3);
        assert!(window(&mut tuner, 12 << 20, clean).is_none());
        assert_eq!(tuner.current(), 3);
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
