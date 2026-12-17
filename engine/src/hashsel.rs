//! Choosing the hash backend for a run, and the dashboard's view of every backend.
//!
//! The CPU is the default. A remote GPU worker is used for a VM only when its gate says the GPU
//! is free, its end-to-end benchmark (network included) beats the CPU, and the VM is not on the
//! local-only list. Any doubt means the CPU. State goes to `workers.json`, each benchmark to
//! `bench-history.jsonl`.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use serde_json::{Value, json};

use crate::hash::{Cpu, HashBackend, Id, measure, pseudo_random};
use crate::paths::{LOCAL_ONLY_VMS, worker_state_dir, workers_conf};
use crate::remote::{Remote, RemoteBackend, WorkerConf, availability, load_confs};
use crate::util::{Res, append_jsonl, log, rfc3339, unix_now, write_json_atomic};

/// Benchmark batch: 48 chunks of 1 MiB, the production chunk size.
const BENCH_CHUNKS: usize = 48;
const BENCH_CHUNK: usize = 1 << 20;
const CPU_HOST: &str = "local";

/// Whether a VM's chunks may be hashed off the backups VM.
pub fn may_leave_vm(vm: &str) -> bool {
    may_leave(LOCAL_ONLY_VMS, vm)
}

fn may_leave(local_only: &[&str], vm: &str) -> bool {
    !local_only.iter().any(|v| v.eq_ignore_ascii_case(vm))
}

pub fn bench_chunks() -> Vec<Vec<u8>> {
    (0..BENCH_CHUNKS)
        .map(|i| pseudo_random(1000 + i as u64, BENCH_CHUNK))
        .collect()
}

/// The backend one VM's ingest uses.
pub struct Plan {
    backend: Arc<dyn HashBackend>,
    remote: Option<Arc<RemoteBackend>>,
    pub why: String,
}

impl Plan {
    pub fn cpu(why: &str) -> Self {
        Plan {
            backend: Arc::new(Cpu),
            remote: None,
            why: why.into(),
        }
    }
    /// Chunks the remote worker hashed during this plan (0 for the CPU).
    pub fn remote_chunks(&self) -> u64 {
        self.remote
            .as_ref()
            .map_or(0, |r| r.chunks.load(Ordering::Relaxed))
    }
}

impl HashBackend for Plan {
    fn verify_reuse(&self) -> bool {
        self.backend.verify_reuse()
    }
    fn name(&self) -> String {
        match &self.remote {
            Some(r) if r.is_bad() => format!("{} then cpu", r.name()),
            _ => self.backend.name(),
        }
    }
    fn hash_batch(&self, chunks: &[&[u8]]) -> Res<Vec<Id>> {
        self.backend.hash_batch(chunks)
    }
}

/// A benchmark result in bytes per second.
#[derive(Clone, Debug)]
pub struct Bench {
    pub hash: f64,
    pub network: Option<f64>,
    pub end_to_end: f64,
    pub at: u64,
}

impl Bench {
    pub fn json(&self) -> Value {
        json!({
            "hash_gb_per_s": round3(self.hash / 1e9),
            "network_mb_per_s": self.network.map(|n| round1(n / 1e6)),
            "end_to_end_gb_per_s": round3(self.end_to_end / 1e9),
            "measured": rfc3339(self.at),
        })
    }
}

fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}
fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

/// Measures a remote worker end to end on the benchmark batch. The batch is checked whole
/// against the CPU first, so a worker that answers wrongly is never benchmarked into use.
pub fn bench_remote(r: &mut Remote, chunks: &[&[u8]]) -> Res<Bench> {
    let bytes: usize = chunks.iter().map(|c| c.len()).sum();
    let want = Cpu.hash_batch(chunks)?;
    let (got, _) = r.hash(chunks)?;
    if got != want {
        return Err("benchmark batch: the worker's hashes differ from the CPU's".into());
    }
    let mut wall = 0f64;
    let mut compute = 0f64;
    for _ in 0..3 {
        let t = Instant::now();
        let (_, c) = r.hash(chunks)?;
        wall += t.elapsed().as_secs_f64();
        compute += c.as_secs_f64();
    }
    let total = (bytes * 3) as f64;
    let transfer = (wall - compute).max(1e-6);
    Ok(Bench {
        hash: total / compute.max(1e-9),
        network: Some(total / transfer),
        end_to_end: total / wall,
        at: unix_now(),
    })
}

/// The selector's one rule: a worker is used only when its end-to-end rate, network included,
/// beats the CPU's.
pub fn beats_cpu(remote: &Bench, cpu: &Bench) -> bool {
    remote.end_to_end > cpu.end_to_end
}

pub fn choice_reason(remote: &Bench, cpu: &Bench) -> String {
    if beats_cpu(remote, cpu) {
        format!(
            "free; end to end {:.3} GB/s beats the CPU's {:.2} GB/s",
            remote.end_to_end / 1e9,
            cpu.end_to_end / 1e9
        )
    } else {
        format!(
            "free; CPU kept: end to end {:.3} GB/s against the CPU's {:.2} GB/s",
            remote.end_to_end / 1e9,
            cpu.end_to_end / 1e9
        )
    }
}

pub fn bench_cpu(chunks: &[&[u8]]) -> Res<Bench> {
    let r = measure(&Cpu, chunks, 5)?;
    Ok(Bench {
        hash: r,
        network: None,
        end_to_end: r,
        at: unix_now(),
    })
}

/// One backend's entry in `workers.json`.
#[derive(Clone, Debug)]
pub struct Entry {
    pub id: String,
    pub kind: String,
    pub host: String,
    pub gpu: Option<String>,
    pub available: bool,
    pub status: String,
    pub reason: String,
    pub checked: u64,
    pub bench: Option<Bench>,
    pub used: bool,
    pub chunks: u64,
    pub run: Option<String>,
    pub sample_checked: u64,
    pub sample_mismatched: u64,
    pub self_test: Option<Value>,
}

impl Entry {
    fn alerts(&self) -> Vec<String> {
        let mut a = Vec::new();
        if let Some(t) = &self.self_test
            && t["ok"] == false
        {
            a.push(format!(
                "self-test failed: {}",
                t["detail"].as_str().unwrap_or("")
            ));
        }
        if self.status == "unreachable" && self.reason.contains("gate free") {
            a.push(format!("unreachable while free: {}", self.reason));
        }
        if self.status == "disabled" {
            a.push(format!("disabled for the run: {}", self.reason));
        }
        a
    }

    pub fn json(&self) -> Value {
        json!({
            "id": self.id,
            "kind": self.kind,
            "host": self.host,
            "gpu": self.gpu,
            "available": self.available,
            "status": self.status,
            "reason": self.reason,
            "checked": rfc3339(self.checked),
            "bench": self.bench.as_ref().map(Bench::json),
            "last_run": {"run": self.run, "used": self.used, "chunks": self.chunks},
            "sample_checks": {"checked": self.sample_checked, "mismatched": self.sample_mismatched},
            "self_test": self.self_test,
            "alerts": self.alerts(),
        })
    }

    /// Carries the fields a later run must not lose (benchmark, self-test) from the old file.
    fn merge_old(&mut self, old: &Value) {
        if self.self_test.is_none() && !old["self_test"].is_null() {
            self.self_test = Some(old["self_test"].clone());
        }
        if self.bench.is_none()
            && let Some(b) = old["bench"].as_object()
        {
            let g = |k: &str| b.get(k).and_then(Value::as_f64);
            if let (Some(h), Some(e)) = (g("hash_gb_per_s"), g("end_to_end_gb_per_s")) {
                self.bench = Some(Bench {
                    hash: h * 1e9,
                    network: g("network_mb_per_s").map(|n| n * 1e6),
                    end_to_end: e * 1e9,
                    at: parse_time(b.get("measured")).unwrap_or(0),
                });
            }
        }
        if self.run.is_none() {
            self.run = old["last_run"]["run"].as_str().map(str::to_string);
            self.used = old["last_run"]["used"].as_bool().unwrap_or(false);
            self.chunks = old["last_run"]["chunks"].as_u64().unwrap_or(0);
            self.sample_checked = old["sample_checks"]["checked"].as_u64().unwrap_or(0);
            self.sample_mismatched = old["sample_checks"]["mismatched"].as_u64().unwrap_or(0);
        }
    }
}

fn parse_time(v: Option<&Value>) -> Option<u64> {
    let s = v?.as_str()?;
    let n = |a: usize, b: usize| s.get(a..b)?.parse::<i64>().ok();
    let days = {
        let (y, m, d) = (n(0, 4)?, n(5, 7)?, n(8, 10)?);
        let y = if m <= 2 { y - 1 } else { y };
        let era = y.div_euclid(400);
        let yoe = y - era * 400;
        let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
        era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
    };
    Some((days * 86_400 + n(11, 13)? * 3600 + n(14, 16)? * 60 + n(17, 19)?) as u64)
}

pub fn workers_path() -> std::path::PathBuf {
    worker_state_dir().join("workers.json")
}

pub fn read_old() -> Value {
    std::fs::read(workers_path())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(Value::Null)
}

pub fn old_entry<'a>(old: &'a Value, id: &str) -> Option<&'a Value> {
    old["backends"]
        .as_array()?
        .iter()
        .find(|e| e["id"].as_str() == Some(id))
}

pub fn write_entries(entries: &[Entry], selected: &str, ingest: Option<f64>) -> Res<()> {
    let old = read_old();
    let mut list = Vec::new();
    for e in entries {
        let mut e = e.clone();
        if let Some(o) = old_entry(&old, &e.id) {
            e.merge_old(o);
        }
        list.push(e.json());
    }
    let ingest = ingest.or_else(|| old["ingest_mb_per_s"].as_f64().map(|m| m * 1e6));
    write_json_atomic(
        &workers_path(),
        &json!({
            "schema": 1,
            "updated": rfc3339(unix_now()),
            "selected": selected,
            "ingest_mb_per_s": ingest.map(|i| round1(i / 1e6)),
            "local_only_vms": LOCAL_ONLY_VMS,
            "backends": list,
        }),
    )
}

pub fn record_bench(id: &str, host: &str, gpu: Option<&str>, b: &Bench, ingest: Option<f64>) {
    let line = json!({
        "time": rfc3339(b.at), "id": id, "host": host, "gpu": gpu,
        "hash_gb_per_s": round3(b.hash / 1e9),
        "network_mb_per_s": b.network.map(|n| round1(n / 1e6)),
        "end_to_end_gb_per_s": round3(b.end_to_end / 1e9),
        "ingest_mb_per_s": ingest.map(|i| round1(i / 1e6)),
    });
    if let Err(e) = append_jsonl(&worker_state_dir().join("bench-history.jsonl"), &line) {
        log(&format!("bench-history not written: {e}"));
    }
}

pub fn cpu_entry(bench: Option<Bench>) -> Entry {
    Entry {
        id: "cpu".into(),
        kind: "cpu".into(),
        host: CPU_HOST.into(),
        gpu: None,
        available: true,
        status: "free".into(),
        reason: "the default backend".into(),
        checked: unix_now(),
        bench,
        used: false,
        chunks: 0,
        run: None,
        sample_checked: 0,
        sample_mismatched: 0,
        self_test: None,
    }
}

pub fn remote_entry(c: &WorkerConf) -> Entry {
    Entry {
        id: c.name.clone(),
        kind: "remote-gpu".into(),
        host: c.ssh.split('@').next_back().unwrap_or("").to_string(),
        gpu: None,
        available: false,
        status: "unknown".into(),
        reason: String::new(),
        checked: unix_now(),
        bench: None,
        used: false,
        chunks: 0,
        run: None,
        sample_checked: 0,
        sample_mismatched: 0,
        self_test: None,
    }
}

/// Status words: free, busy, unreachable, disabled.
pub fn status_of(free: bool, why: &str) -> &'static str {
    if free {
        "free"
    } else if why.starts_with("unreachable") || why.contains("unreadable") {
        "unreachable"
    } else {
        "busy"
    }
}

/// The hash backends of one backup run.
pub struct Session {
    run: String,
    entries: Vec<Entry>,
    chosen: Option<(usize, Arc<RemoteBackend>)>,
}

impl Session {
    /// Benchmarks the CPU, checks every configured worker's gate, and benchmarks the free ones.
    pub fn start(run: &str) -> Self {
        let data = bench_chunks();
        let refs: Vec<&[u8]> = data.iter().map(Vec::as_slice).collect();
        let cpu = bench_cpu(&refs).ok();
        if let Some(b) = &cpu {
            record_bench("cpu", CPU_HOST, None, b, None);
        }
        let mut entries = vec![cpu_entry(cpu.clone())];
        let mut chosen: Option<(usize, Arc<RemoteBackend>)> = None;
        for c in load_confs(&workers_conf()) {
            let mut e = remote_entry(&c);
            let (free, why) = availability(&c, None);
            e.available = free;
            e.status = status_of(free, &why).into();
            e.reason = why;
            if free {
                match Remote::connect(&c).and_then(|mut r| {
                    let st = r.status()?;
                    let b = bench_remote(&mut r, &refs);
                    Ok((r, st, b))
                }) {
                    Ok((r, st, Ok(b))) => {
                        e.gpu = st["backend"].as_str().map(str::to_string);
                        record_bench(&e.id, &e.host, e.gpu.as_deref(), &b, None);
                        let faster = cpu.as_ref().is_some_and(|c| beats_cpu(&b, c));
                        e.reason = match &cpu {
                            Some(c) => choice_reason(&b, c),
                            None => "free; the CPU benchmark failed, so the CPU is kept".into(),
                        };
                        e.bench = Some(b.clone());
                        let better = chosen.as_ref().is_none_or(|(i, _)| {
                            entries[*i]
                                .bench
                                .as_ref()
                                .is_none_or(|o: &Bench| b.end_to_end > o.end_to_end)
                        });
                        if faster && better {
                            entries.push(e);
                            let idx = entries.len() - 1;
                            chosen = Some((idx, Arc::new(RemoteBackend::new(c, r))));
                            continue;
                        }
                        r.close();
                    }
                    Ok((r, _, Err(err))) => {
                        r.close();
                        e.available = false;
                        e.status = "disabled".into();
                        e.reason = err;
                    }
                    Err(err) => {
                        e.available = false;
                        e.status = "unreachable".into();
                        e.reason = format!("gate free, but {err}");
                    }
                }
            }
            entries.push(e);
        }
        let s = Session {
            run: run.into(),
            entries,
            chosen,
        };
        log(&format!(
            "hashing: {}",
            s.chosen.as_ref().map_or("cpu".into(), |(_, r)| r.name())
        ));
        s
    }

    /// A CPU-only session (tests, and commands that need no workers).
    #[cfg(test)]
    pub fn cpu_only(run: &str) -> Self {
        Session {
            run: run.into(),
            entries: vec![cpu_entry(None)],
            chosen: None,
        }
    }

    pub fn plan_for(&self, vm: &str) -> Plan {
        if !may_leave_vm(vm) {
            return Plan::cpu("local-only VM: its chunks stay on the local CPU");
        }
        match &self.chosen {
            Some((_, r)) if !r.is_bad() => Plan {
                backend: r.clone(),
                remote: Some(r.clone()),
                why: "remote worker beats the CPU".into(),
            },
            Some(_) => Plan::cpu("worker disabled for the rest of the run"),
            None => Plan::cpu("no worker beats the CPU"),
        }
    }

    pub fn absorb(&mut self, plan: &Plan) {
        let n = plan.remote_chunks();
        if n == 0 && plan.remote.is_none() {
            self.entries[0].used = true;
        }
    }

    /// Closes the worker and writes `workers.json`.
    pub fn finish(mut self, ingest: Option<f64>) {
        let mut selected = "cpu".to_string();
        for e in &mut self.entries {
            e.run = Some(self.run.clone());
        }
        if let Some((i, r)) = &self.chosen {
            let e = &mut self.entries[*i];
            e.chunks = r.chunks.load(Ordering::Relaxed);
            e.used = e.chunks > 0;
            e.sample_checked = r.checked.load(Ordering::Relaxed);
            e.sample_mismatched = r.mismatched.load(Ordering::Relaxed);
            if let Some(why) = r.bad.lock().expect("lock").clone() {
                e.status = "disabled".into();
                e.available = false;
                e.reason = why;
            }
            if e.used {
                selected = e.id.clone();
            }
            r.close();
        }
        if let Err(e) = write_entries(&self.entries, &selected, ingest) {
            log(&format!("workers.json not written: {e}"));
        }
    }
}

/// `bench-hash`: every backend's GB/s, the remote ones end to end, beside the measured ingest.
pub fn bench_command() -> Res<()> {
    let data = bench_chunks();
    let refs: Vec<&[u8]> = data.iter().map(Vec::as_slice).collect();
    let old = read_old();
    let ingest = old["ingest_mb_per_s"].as_f64().map(|m| m * 1e6);
    let cpu = bench_cpu(&refs)?;
    record_bench("cpu", CPU_HOST, None, &cpu, ingest);
    println!(
        "cpu ({CPU_HOST}, {} threads, BLAKE3 on a repeated {} MiB memory batch): {:.2} GB/s",
        rayon::current_num_threads(),
        (BENCH_CHUNKS * BENCH_CHUNK) >> 20,
        cpu.hash / 1e9
    );
    let mut entries = vec![cpu_entry(Some(cpu.clone()))];
    let mut best: Option<(String, f64)> = None;
    for c in load_confs(&workers_conf()) {
        let mut e = remote_entry(&c);
        let (free, why) = availability(&c, None);
        e.available = free;
        e.status = status_of(free, &why).into();
        e.reason = why.clone();
        if free {
            match Remote::connect(&c).and_then(|mut r| {
                let st = r.status();
                let b = bench_remote(&mut r, &refs);
                r.close();
                Ok((st?, b?))
            }) {
                Ok((st, b)) => {
                    e.gpu = st["backend"].as_str().map(str::to_string);
                    record_bench(&e.id, &e.host, e.gpu.as_deref(), &b, ingest);
                    println!(
                        "{} ({}): hash {:.2} GB/s, network {:.0} MB/s, end to end {:.2} GB/s; worker's own measurement {}",
                        e.id,
                        e.gpu.as_deref().unwrap_or("?"),
                        b.hash / 1e9,
                        b.network.unwrap_or(0.0) / 1e6,
                        b.end_to_end / 1e9,
                        st["measured"]
                    );
                    if beats_cpu(&b, &cpu) && best.as_ref().is_none_or(|(_, r)| b.end_to_end > *r) {
                        best = Some((e.id.clone(), b.end_to_end));
                    }
                    e.reason = choice_reason(&b, &cpu);
                    e.bench = Some(b);
                }
                Err(err) => {
                    e.status = "unreachable".into();
                    e.available = false;
                    e.reason = format!("gate free, but {err}");
                    println!("{}: {}", e.id, e.reason);
                }
            }
        } else {
            println!("{}: not measured: {why}", e.id);
        }
        entries.push(e);
    }
    match ingest {
        Some(i) => println!("ingest (last backup run): {:.0} MB/s", i / 1e6),
        None => println!("ingest: no backup run measured yet"),
    }
    println!(
        "the selector would choose: {}",
        best.as_ref().map_or("cpu", |(id, _)| id.as_str())
    );
    write_entries(&entries, "cpu", None)
}

/// The worker's hash backend: `cpu`, `gpu` (an error if the GPU cannot open or misses a
/// reference vector), or `auto`, which opens the GPU only when the gate is free, checks the
/// reference vectors and the benchmark batch against the CPU, and keeps whichever measured
/// faster. Returns the backend and the measurements for the status reply.
pub fn worker_backend(
    kind: &str,
    adapter: Option<&str>,
    gate_free: bool,
) -> Res<(Box<dyn HashBackend>, Value)> {
    match kind {
        "cpu" => Ok((Box::new(Cpu), Value::Null)),
        "gpu" | "auto" => {
            if kind == "auto" && !gate_free {
                return Ok((Box::new(Cpu), json!({"gpu": "not opened: gate busy"})));
            }
            match open_gpu(adapter) {
                Ok((g, gpu_rate)) if kind == "gpu" => {
                    Ok((g, json!({"gpu_gb_per_s": round3(gpu_rate / 1e9)})))
                }
                Ok((g, gpu_rate)) => {
                    let data = bench_chunks();
                    let refs: Vec<&[u8]> = data.iter().map(Vec::as_slice).collect();
                    let cpu_rate = measure(&Cpu, &refs, 3)?;
                    let m = json!({
                        "gpu": g.name(),
                        "gpu_gb_per_s": round3(gpu_rate / 1e9),
                        "cpu_gb_per_s": round3(cpu_rate / 1e9),
                    });
                    if gpu_rate > cpu_rate {
                        Ok((g, m))
                    } else {
                        Ok((Box::new(Cpu), m))
                    }
                }
                Err(e) if kind == "gpu" => Err(e),
                Err(e) => Ok((Box::new(Cpu), json!({"gpu": e}))),
            }
        }
        k => Err(format!("unknown backend {k}")),
    }
}

/// Opens the GPU backend, proves it on the reference vectors and the benchmark batch, and
/// measures it.
#[cfg(feature = "gpu")]
fn open_gpu(adapter: Option<&str>) -> Res<(Box<dyn HashBackend>, f64)> {
    let g = crate::gpu::Gpu::new(adapter)?;
    let vecs: Vec<Vec<u8>> = crate::hash::vectors::VECTORS
        .iter()
        .map(|(n, _)| crate::hash::vectors::vector_input(*n))
        .collect();
    let refs: Vec<&[u8]> = vecs.iter().map(Vec::as_slice).collect();
    for ((n, want), h) in crate::hash::vectors::VECTORS
        .iter()
        .zip(g.hash_batch(&refs)?)
    {
        if crate::store::crypto::to_hex(&h) != *want {
            return Err(format!(
                "{}: reference vector of {n} bytes differs",
                g.name()
            ));
        }
    }
    let data = bench_chunks();
    let refs: Vec<&[u8]> = data.iter().map(Vec::as_slice).collect();
    if g.hash_batch(&refs)? != Cpu.hash_batch(&refs)? {
        return Err(format!(
            "{}: benchmark batch differs from the CPU",
            g.name()
        ));
    }
    let rate = measure(&g, &refs, 3)?;
    Ok((Box::new(g), rate))
}

#[cfg(not(feature = "gpu"))]
fn open_gpu(_adapter: Option<&str>) -> Res<(Box<dyn HashBackend>, f64)> {
    Err("built without the gpu feature".into())
}

/// One worker's self-test: the BLAKE3 reference vectors, random chunks against the CPU, and a
/// deliberately wrong answer that the sample check must catch.
pub fn self_test(r: &mut Remote) -> Res<String> {
    let vecs: Vec<Vec<u8>> = crate::hash::vectors::VECTORS
        .iter()
        .map(|(n, _)| crate::hash::vectors::vector_input(*n))
        .collect();
    let refs: Vec<&[u8]> = vecs.iter().map(Vec::as_slice).collect();
    let (got, _) = r.hash(&refs)?;
    for ((n, want), h) in crate::hash::vectors::VECTORS.iter().zip(&got) {
        if crate::store::crypto::to_hex(h) != *want {
            return Err(format!("reference vector of {n} bytes differs"));
        }
    }
    let rnd: Vec<Vec<u8>> = (0..64u64)
        .map(|i| pseudo_random(7000 + i, 1 + (i as usize * 65_537) % (4 << 20)))
        .collect();
    let rr: Vec<&[u8]> = rnd.iter().map(Vec::as_slice).collect();
    let (got, _) = r.hash(&rr)?;
    if got != Cpu.hash_batch(&rr)? {
        return Err("random chunks differ from the CPU".into());
    }
    let few = &rr[..crate::remote::CHECK_ALL_UP_TO];
    let (bad, _) = r.hash_op(b'T', few)?;
    let which = crate::remote::sample_indices(few.len());
    if crate::remote::sample_check(few, &bad, &which).is_ok() {
        return Err("a corrupted answer passed the sample check".into());
    }
    Ok(format!(
        "{} reference vectors, 64 random chunks match; a corrupted answer was caught",
        crate::hash::vectors::VECTORS.len()
    ))
}

/// `worker-test <id|all>`: runs the self-test on each free worker and records it.
pub fn worker_test(which: &str) -> Res<bool> {
    let mut entries = vec![cpu_entry(None)];
    let mut all_ok = true;
    for c in load_confs(&workers_conf()) {
        let mut e = remote_entry(&c);
        let (free, why) = availability(&c, None);
        e.available = free;
        e.status = status_of(free, &why).into();
        e.reason = why.clone();
        if which == "all" || which == c.name {
            let result = if free {
                Remote::connect(&c).and_then(|mut r| {
                    let st = r.status();
                    let t = self_test(&mut r);
                    r.close();
                    let st = st?;
                    e.gpu = st["backend"].as_str().map(str::to_string);
                    let t = t?;
                    // A worker that kept its CPU still has its GPU shader tested, by asking for it.
                    if st["measured"]["gpu_gb_per_s"].is_number()
                        && !st["backend"].as_str().unwrap_or("").starts_with("gpu")
                    {
                        let mut g = Remote::connect_with(&c, Some("backend=gpu"))?;
                        let gst = g.status();
                        let gt = self_test(&mut g);
                        g.close();
                        let name = gst?["backend"].as_str().unwrap_or("?").to_string();
                        gt.map_err(|e| format!("on {name}: {e}"))?;
                        return Ok(format!("{t}; on {name} too"));
                    }
                    Ok(t)
                })
            } else {
                Err(format!("skipped: {why}"))
            };
            let skipped = !free;
            let (ok, detail) = match result {
                Ok(d) => (json!(true), d),
                Err(d) if skipped => (Value::Null, d),
                Err(d) => (json!(false), d),
            };
            println!(
                "{}: {} {}",
                c.name,
                if ok == true {
                    "PASS"
                } else if skipped {
                    "SKIP"
                } else {
                    "FAIL"
                },
                detail
            );
            if ok == false {
                all_ok = false;
            }
            e.self_test = Some(json!({"ok": ok, "time": rfc3339(unix_now()), "detail": detail}));
        }
        entries.push(e);
    }
    write_entries(&entries, "cpu", None)?;
    Ok(all_ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No VM is local-only: secrets takes any backup method. The list still works when filled.
    #[test]
    fn secrets_takes_any_backup_method() {
        assert!(LOCAL_ONLY_VMS.is_empty());
        assert!(may_leave_vm("secrets"));
        assert!(may_leave_vm("CertStore"));
        assert!(!may_leave(&["secrets"], "Secrets"));
        assert!(may_leave(&["secrets"], "CertStore"));
        let s = Session::cpu_only("20261116-070000");
        assert!(!s.plan_for("secrets").why.contains("local-only"));
    }

    #[test]
    fn the_selector_keeps_the_cpu_unless_a_worker_wins_end_to_end() {
        let cpu = Bench {
            hash: 19.2e9,
            network: None,
            end_to_end: 19.2e9,
            at: 0,
        };
        let remote = Bench {
            hash: 40e9,
            network: Some(110e6),
            end_to_end: 0.11e9,
            at: 0,
        };
        assert!(!beats_cpu(&remote, &cpu));
        assert!(choice_reason(&remote, &cpu).contains("CPU kept"));
        let fast = Bench {
            end_to_end: 25e9,
            ..remote
        };
        assert!(beats_cpu(&fast, &cpu));
    }

    #[test]
    fn worker_backend_choices() {
        assert_eq!(worker_backend("cpu", None, true).unwrap().0.name(), "cpu");
        assert!(worker_backend("tpu", None, true).is_err());
        // A busy gate keeps auto off the GPU entirely.
        let (b, m) = worker_backend("auto", None, false).unwrap();
        assert_eq!(b.name(), "cpu");
        assert_eq!(m["gpu"], "not opened: gate busy");
        #[cfg(not(feature = "gpu"))]
        assert!(worker_backend("gpu", None, true).is_err());
    }

    #[test]
    fn the_cpu_entry_is_local_on_any_machine() {
        let entry = cpu_entry(None).json();
        assert_eq!(entry["id"], "cpu");
        assert_eq!(entry["host"], "local");
    }

    #[test]
    fn entry_alerts() {
        let mut e = cpu_entry(None);
        assert!(e.alerts().is_empty());
        e.self_test = Some(json!({"ok": false, "detail": "vector 3 differs"}));
        assert_eq!(e.alerts().len(), 1);
        e.self_test = None;
        e.status = "busy".into();
        e.reason = "busy: voice call".into();
        assert!(e.alerts().is_empty(), "busy is not an alert");
        e.status = "unreachable".into();
        e.reason = "gate free, but connection refused".into();
        assert_eq!(e.alerts().len(), 1);
    }

    #[test]
    fn times_round_trip() {
        let t = 1_794_700_800 + 3_723;
        assert_eq!(parse_time(Some(&json!(rfc3339(t)))), Some(t));
        assert_eq!(parse_time(Some(&json!("junk"))), None);
    }
}
