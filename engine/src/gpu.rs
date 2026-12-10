//! BLAKE3 as a wgpu compute shader (`gpu` feature), bit-identical to the `blake3` crate.
//!
//! A batch is laid out with each chunk at a 64-byte boundary and zero padded. One dispatch
//! compresses every 1 KiB BLAKE3 leaf of every chunk (16 blocks each, one invocation per leaf);
//! then one dispatch per tree level joins pairs of chaining values, an odd last node carried up
//! unchanged, until each chunk has its root. A chunk of one leaf is finished by the leaf pass.
//! The backend holds about 80 MiB of GPU memory and as much mapped host memory for staging; a
//! larger batch runs as several dispatch groups.

use std::num::NonZeroU64;
use std::sync::Mutex;

use crate::hash::{HashBackend, Id};
use crate::util::Res;

const IV: [u32; 8] = [
    0x6A09_E667,
    0xBB67_AE85,
    0x3C6E_F372,
    0xA54F_F53A,
    0x510E_527F,
    0x9B05_688C,
    0x1F83_D9AB,
    0x5BE0_CD19,
];
const PERM: [usize; 16] = [2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8];
/// The state words each G of a round mixes: four columns, then four diagonals.
const G_ARGS: [(usize, usize, usize, usize); 8] = [
    (0, 4, 8, 12),
    (1, 5, 9, 13),
    (2, 6, 10, 14),
    (3, 7, 11, 15),
    (0, 5, 10, 15),
    (1, 6, 11, 12),
    (2, 7, 8, 13),
    (3, 4, 9, 14),
];

/// Input bytes per dispatch group, padding included.
const DATA_BUDGET: u64 = 64 << 20;
/// Leaves per dispatch group: the budget's 64 Ki leaves plus one partial leaf per chunk of a
/// full worker batch.
const MAX_LEAVES: u64 = (DATA_BUDGET >> 10) + 4096;
const NONE: u32 = u32::MAX;
const ROOT_BIT: u32 = 1 << 31;
const WG: u32 = 64;

/// The compression function, unrolled with the message schedule as constant indices.
fn compress_wgsl() -> String {
    let mut s = String::from(
        "fn compress(cv: array<u32, 8>, m: array<u32, 16>, t: u32, len: u32, flags: u32) -> array<u32, 8> {\n",
    );
    for i in 0..8 {
        s += &format!("    var v{i} = cv[{i}];\n");
    }
    for (i, w) in IV.iter().take(4).enumerate() {
        s += &format!("    var v{} = {w:#010x}u;\n", i + 8);
    }
    s += "    var v12 = t;\n    var v13 = 0u;\n    var v14 = len;\n    var v15 = flags;\n";
    let mut sched: [usize; 16] = std::array::from_fn(|i| i);
    for _ in 0..7 {
        for (g, (a, b, c, d)) in G_ARGS.iter().enumerate() {
            let (x, y) = (sched[2 * g], sched[2 * g + 1]);
            s += &format!(
                "    v{a} = v{a} + v{b} + m[{x}]; v{d} = rotr(v{d} ^ v{a}, 16u); v{c} = v{c} + v{d}; v{b} = rotr(v{b} ^ v{c}, 12u);\n"
            );
            s += &format!(
                "    v{a} = v{a} + v{b} + m[{y}]; v{d} = rotr(v{d} ^ v{a}, 8u); v{c} = v{c} + v{d}; v{b} = rotr(v{b} ^ v{c}, 7u);\n"
            );
        }
        sched = std::array::from_fn(|i| sched[PERM[i]]);
    }
    s += "    return array<u32, 8>(v0 ^ v8, v1 ^ v9, v2 ^ v10, v3 ^ v11, v4 ^ v12, v5 ^ v13, v6 ^ v14, v7 ^ v15);\n}\n";
    s
}

/// Leaf entry: (data offset in 16-byte units, length | ROOT_BIT, leaf counter, output slot).
/// Parent entry: (left node, right node or NONE, output slot, 1 when this is the root).
/// A root goes to `roots[slot]`, anything else to `dst[slot]`.
fn shader() -> String {
    let iv = IV
        .iter()
        .map(|w| format!("{w:#010x}u"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        r#"
@group(0) @binding(0) var<storage, read> data: array<vec4<u32>>;
@group(0) @binding(1) var<storage, read> table: array<vec4<u32>>;
@group(0) @binding(2) var<storage, read> src: array<u32>;
@group(0) @binding(3) var<storage, read_write> dst: array<u32>;
@group(0) @binding(4) var<storage, read_write> roots: array<u32>;

const IV = array<u32, 8>({iv});

fn rotr(x: u32, n: u32) -> u32 {{
    return (x >> n) | (x << (32u - n));
}}

{compress}
fn put(cv: array<u32, 8>, slot: u32, root: bool) {{
    let o = slot * 8u;
    if (root) {{
        roots[o] = cv[0]; roots[o + 1u] = cv[1]; roots[o + 2u] = cv[2]; roots[o + 3u] = cv[3];
        roots[o + 4u] = cv[4]; roots[o + 5u] = cv[5]; roots[o + 6u] = cv[6]; roots[o + 7u] = cv[7];
    }} else {{
        dst[o] = cv[0]; dst[o + 1u] = cv[1]; dst[o + 2u] = cv[2]; dst[o + 3u] = cv[3];
        dst[o + 4u] = cv[4]; dst[o + 5u] = cv[5]; dst[o + 6u] = cv[6]; dst[o + 7u] = cv[7];
    }}
}}

@compute @workgroup_size({WG})
fn leaf(@builtin(global_invocation_id) id: vec3<u32>) {{
    let i = id.x;
    if (i >= arrayLength(&table)) {{ return; }}
    let e = table[i];
    let len = e.y & 0x7fffffffu;
    let root = (e.y & 0x80000000u) != 0u;
    let blocks = max(1u, (len + 63u) / 64u);
    var cv = IV;
    for (var b = 0u; b < blocks; b = b + 1u) {{
        let q = e.x + b * 4u;
        let w0 = data[q];
        let w1 = data[q + 1u];
        let w2 = data[q + 2u];
        let w3 = data[q + 3u];
        let m = array<u32, 16>(w0.x, w0.y, w0.z, w0.w, w1.x, w1.y, w1.z, w1.w,
                               w2.x, w2.y, w2.z, w2.w, w3.x, w3.y, w3.z, w3.w);
        var flags = 0u;
        var bl = 64u;
        if (b == 0u) {{ flags = flags | 1u; }}
        if (b + 1u == blocks) {{
            flags = flags | 2u;
            bl = len - b * 64u;
            if (root) {{ flags = flags | 8u; }}
        }}
        cv = compress(cv, m, e.z, bl, flags);
    }}
    put(cv, e.w, root);
}}

@compute @workgroup_size({WG})
fn parent(@builtin(global_invocation_id) id: vec3<u32>) {{
    let i = id.x;
    if (i >= arrayLength(&table)) {{ return; }}
    let e = table[i];
    let l = e.x * 8u;
    let left = array<u32, 8>(src[l], src[l + 1u], src[l + 2u], src[l + 3u],
                             src[l + 4u], src[l + 5u], src[l + 6u], src[l + 7u]);
    if (e.y == 0xffffffffu) {{
        put(left, e.z, false);
        return;
    }}
    let r = e.y * 8u;
    let m = array<u32, 16>(left[0], left[1], left[2], left[3], left[4], left[5], left[6], left[7],
                           src[r], src[r + 1u], src[r + 2u], src[r + 3u],
                           src[r + 4u], src[r + 5u], src[r + 6u], src[r + 7u]);
    var flags = 4u;
    if (e.w != 0u) {{ flags = 12u; }}
    put(compress(IV, m, 0u, 64u, flags), e.z, e.w != 0u);
}}
"#,
        compress = compress_wgsl()
    )
}

/// One dispatch group's layout: where each chunk sits, the leaf table and each level's table.
struct Layout {
    /// (chunk index in the batch, byte offset in the data buffer)
    places: Vec<(usize, u64)>,
    data_bytes: u64,
    leaves: Vec<[u32; 4]>,
    levels: Vec<Vec<[u32; 4]>>,
}

fn padded(len: usize) -> u64 {
    (len.max(1) as u64).div_ceil(64) * 64
}

fn leaf_count(len: usize) -> u64 {
    (len.max(1) as u64).div_ceil(1024)
}

/// Splits a batch into dispatch groups within the data and leaf budgets.
fn groups(chunks: &[&[u8]]) -> Res<Vec<std::ops::Range<usize>>> {
    let mut out = Vec::new();
    let (mut start, mut bytes, mut leaves) = (0usize, 0u64, 0u64);
    for (i, c) in chunks.iter().enumerate() {
        let (p, l) = (padded(c.len()), leaf_count(c.len()));
        if p > DATA_BUDGET {
            return Err(format!(
                "gpu: a chunk of {} bytes exceeds the {} MiB dispatch budget",
                c.len(),
                DATA_BUDGET >> 20
            ));
        }
        if bytes + p > DATA_BUDGET || leaves + l > MAX_LEAVES {
            out.push(start..i);
            (start, bytes, leaves) = (i, 0, 0);
        }
        bytes += p;
        leaves += l;
    }
    if start < chunks.len() {
        out.push(start..chunks.len());
    }
    Ok(out)
}

fn layout(chunks: &[&[u8]]) -> Layout {
    let mut l = Layout {
        places: Vec::with_capacity(chunks.len()),
        data_bytes: 0,
        leaves: Vec::new(),
        levels: Vec::new(),
    };
    // Per chunk: its first node slot and its leaf count; nodes of a chunk stay contiguous.
    let mut trees: Vec<(u32, u32, u32)> = Vec::new();
    for (ci, c) in chunks.iter().enumerate() {
        let off = l.data_bytes;
        l.places.push((ci, off));
        let n = leaf_count(c.len()) as u32;
        let base = l.leaves.len() as u32;
        let root = n == 1;
        for j in 0..n {
            let len = (c.len() - (j as usize * 1024).min(c.len())).min(1024) as u32;
            let at = ((off + u64::from(j) * 1024) / 16) as u32;
            let slot = if root { ci as u32 } else { base + j };
            l.leaves
                .push([at, len | if root { ROOT_BIT } else { 0 }, j, slot]);
        }
        if !root {
            trees.push((ci as u32, base, n));
        }
        l.data_bytes += padded(c.len());
    }
    while !trees.is_empty() {
        let mut level = Vec::new();
        for (ci, base, n) in &mut trees {
            let out = n.div_ceil(2);
            for k in 0..out {
                let right = if 2 * k + 1 < *n {
                    *base + 2 * k + 1
                } else {
                    NONE
                };
                let root = *n == 2;
                let slot = if root { *ci } else { *base + k };
                level.push([*base + 2 * k, right, slot, u32::from(root)]);
            }
            *n = out;
        }
        trees.retain(|t| t.2 > 1);
        l.levels.push(level);
    }
    l
}

struct Buffers {
    data: wgpu::Buffer,
    table: wgpu::Buffer,
    cv: [wgpu::Buffer; 2],
    roots: wgpu::Buffer,
    readback: wgpu::Buffer,
    upload: wgpu::Buffer,
}

pub struct Gpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
    leaf: wgpu::ComputePipeline,
    parent: wgpu::ComputePipeline,
    leaf_bgl: wgpu::BindGroupLayout,
    parent_bgl: wgpu::BindGroupLayout,
    align: u64,
    table_bytes: u64,
    bufs: Mutex<Buffers>,
    pub adapter: String,
}

fn entry(binding: u32, read_only: bool) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { read_only },
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

fn primary_adapters() -> Vec<wgpu::Adapter> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::PRIMARY,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    pollster::block_on(instance.enumerate_adapters(wgpu::Backends::PRIMARY))
}

/// Every adapter wgpu can see: (name, device type, backend).
pub fn adapters() -> Vec<(String, String, String)> {
    primary_adapters()
        .into_iter()
        .map(|a| {
            let i = a.get_info();
            (
                i.name,
                format!("{:?}", i.device_type),
                format!("{:?}", i.backend),
            )
        })
        .collect()
}

impl Gpu {
    /// Opens the adapter whose name contains `filter` (any case), or else the first discrete
    /// GPU, then an integrated one, then anything (a software rasterizer last).
    pub fn new(filter: Option<&str>) -> Res<Self> {
        let mut list = primary_adapters();
        let rank = |t: wgpu::DeviceType| match t {
            wgpu::DeviceType::DiscreteGpu => 0,
            wgpu::DeviceType::IntegratedGpu => 1,
            wgpu::DeviceType::VirtualGpu => 2,
            wgpu::DeviceType::Other => 3,
            wgpu::DeviceType::Cpu => 4,
        };
        list.sort_by_key(|a| rank(a.get_info().device_type));
        let adapter = match filter {
            Some(f) => {
                let f = f.to_lowercase();
                list.into_iter()
                    .find(|a| a.get_info().name.to_lowercase().contains(&f))
                    .ok_or_else(|| format!("gpu: no adapter named like {f:?}"))?
            }
            None => list
                .into_iter()
                .next()
                .ok_or("gpu: no adapter".to_string())?,
        };
        let info = adapter.get_info();
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("airgap-blake3"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default(),
            experimental_features: wgpu::ExperimentalFeatures::disabled(),
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            trace: wgpu::Trace::Off,
        }))
        .map_err(|e| format!("gpu: {}: {e}", info.name))?;
        let align = u64::from(device.limits().min_storage_buffer_offset_alignment);
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("blake3"),
            source: wgpu::ShaderSource::Wgsl(shader().into()),
        });
        let leaf_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("leaf"),
            entries: &[
                entry(0, true),
                entry(1, true),
                entry(3, false),
                entry(4, false),
            ],
        });
        let parent_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("parent"),
            entries: &[
                entry(1, true),
                entry(2, true),
                entry(3, false),
                entry(4, false),
            ],
        });
        let pipeline = |bgl: &wgpu::BindGroupLayout, name: &str| {
            let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(name),
                bind_group_layouts: &[Some(bgl)],
                immediate_size: 0,
            });
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(name),
                layout: Some(&layout),
                module: &module,
                entry_point: Some(name),
                compilation_options: Default::default(),
                cache: None,
            })
        };
        let leaf = pipeline(&leaf_bgl, "leaf");
        let parent = pipeline(&parent_bgl, "parent");
        // Leaves, then every level's entries (at most one per leaf in all), each region aligned.
        let table_bytes = (2 * MAX_LEAVES) * 16 + 64 * align;
        let buf = |label: &str, size: u64, usage: wgpu::BufferUsages| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size,
                usage,
                mapped_at_creation: false,
            })
        };
        use wgpu::BufferUsages as U;
        let bufs = Buffers {
            data: buf("data", DATA_BUDGET, U::STORAGE | U::COPY_DST),
            table: buf("table", table_bytes, U::STORAGE | U::COPY_DST),
            cv: [
                buf("cv0", MAX_LEAVES * 32, U::STORAGE),
                buf("cv1", MAX_LEAVES * 32, U::STORAGE),
            ],
            roots: buf("roots", MAX_LEAVES * 32, U::STORAGE | U::COPY_SRC),
            readback: buf("readback", MAX_LEAVES * 32, U::MAP_READ | U::COPY_DST),
            upload: buf(
                "upload",
                DATA_BUDGET + table_bytes,
                U::MAP_WRITE | U::COPY_SRC,
            ),
        };
        Ok(Gpu {
            device,
            queue,
            leaf,
            parent,
            leaf_bgl,
            parent_bgl,
            align,
            table_bytes,
            bufs: Mutex::new(bufs),
            adapter: info.name,
        })
    }

    fn run_group(&self, b: &Buffers, chunks: &[&[u8]]) -> Res<Vec<Id>> {
        let t0 = std::time::Instant::now();
        let prof = std::env::var("AIRGAP_GPU_PROFILE").is_ok();
        let l = layout(chunks);
        // Tables: the leaves at 0, each level at the next aligned offset.
        let mut table: Vec<u8> = Vec::new();
        let mut regions = Vec::new();
        for t in std::iter::once(&l.leaves).chain(l.levels.iter()) {
            let at = (table.len() as u64).div_ceil(self.align) * self.align;
            table.resize(at as usize, 0);
            table.extend_from_slice(bytemuck::cast_slice(t));
            regions.push((at, t.len() as u64));
        }
        if table.len() as u64 > self.table_bytes {
            return Err("gpu: tables exceed their buffer".into());
        }
        // One mapped staging buffer, reused, holds the data (each chunk at its offset, zero
        // padded to 64 bytes) and then the tables; a fresh mapping per batch cost a page fault
        // per 4 KiB.
        let (db, tb) = (l.data_bytes, table.len() as u64);
        if db == 0 {
            return Err("gpu: empty group".into());
        }
        {
            let slice = b.upload.slice(0..db + tb);
            let (tx, rx) = std::sync::mpsc::channel();
            slice.map_async(wgpu::MapMode::Write, move |r| {
                let _ = tx.send(r);
            });
            self.device
                .poll(wgpu::PollType::wait_indefinitely())
                .map_err(|e| format!("gpu: {e}"))?;
            rx.recv()
                .map_err(|e| format!("gpu: {e}"))?
                .map_err(|e| format!("gpu: staging: {e}"))?;
            let mut view = slice.get_mapped_range_mut().map_err(|e| {
                b.upload.unmap();
                format!("gpu: staging: {e}")
            })?;
            for &(ci, off) in &l.places {
                let c = chunks[ci];
                let (s, e) = (off as usize, off as usize + padded(c.len()) as usize);
                view.slice(s..s + c.len()).copy_from_slice(c);
                view.slice(s + c.len()..e).fill(0);
            }
            view.slice(db as usize..).copy_from_slice(&table);
        }
        b.upload.unmap();
        let mut enc = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        enc.copy_buffer_to_buffer(&b.upload, 0, &b.data, 0, db);
        enc.copy_buffer_to_buffer(&b.upload, db, &b.table, 0, tb);
        let t1 = t0.elapsed();
        let mut t_copy = std::time::Duration::ZERO;
        if prof {
            self.queue.submit([enc.finish()]);
            self.device
                .poll(wgpu::PollType::wait_indefinitely())
                .map_err(|e| format!("gpu: {e}"))?;
            t_copy = t0.elapsed() - t1;
            enc = self
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        }

        let range = |at: u64, n: u64| {
            wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                buffer: &b.table,
                offset: at,
                size: NonZeroU64::new(n * 16),
            })
        };
        for (lvl, &(at, n)) in regions.iter().enumerate() {
            if n == 0 {
                continue;
            }
            let bg = if lvl == 0 {
                self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: None,
                    layout: &self.leaf_bgl,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: b.data.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: range(at, n),
                        },
                        wgpu::BindGroupEntry {
                            binding: 3,
                            resource: b.cv[0].as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 4,
                            resource: b.roots.as_entire_binding(),
                        },
                    ],
                })
            } else {
                // Level k reads what level k-1 wrote: leaves land in cv[0], level 1 in cv[1], ...
                let (s, d) = (&b.cv[(lvl - 1) % 2], &b.cv[lvl % 2]);
                self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: None,
                    layout: &self.parent_bgl,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: range(at, n),
                        },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: s.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 3,
                            resource: d.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 4,
                            resource: b.roots.as_entire_binding(),
                        },
                    ],
                })
            };
            let mut pass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor::default());
            pass.set_pipeline(if lvl == 0 { &self.leaf } else { &self.parent });
            pass.set_bind_group(0, &bg, &[]);
            pass.dispatch_workgroups((n as u32).div_ceil(WG), 1, 1);
        }
        let out = chunks.len() as u64 * 32;
        enc.copy_buffer_to_buffer(&b.roots, 0, &b.readback, 0, out);
        self.queue.submit([enc.finish()]);
        let t2 = t0.elapsed() - t_copy;

        let slice = b.readback.slice(0..out);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        self.device
            .poll(wgpu::PollType::wait_indefinitely())
            .map_err(|e| format!("gpu: {e}"))?;
        rx.recv()
            .map_err(|e| format!("gpu: {e}"))?
            .map_err(|e| format!("gpu: readback: {e}"))?;
        let ids = {
            let mapped = slice.get_mapped_range().map_err(|e| {
                b.readback.unmap();
                format!("gpu: readback: {e}")
            })?;
            let (ids, _) = mapped.as_chunks::<32>();
            ids.to_vec()
        };
        b.readback.unmap();
        if prof {
            eprintln!(
                "gpu group of {} MiB: layout and staging {:?}, PCIe copy {:?}, encode {:?}, compute and read {:?}",
                db >> 20,
                t1,
                t_copy,
                t2 - t1,
                t0.elapsed() - t2 - t_copy
            );
        }
        Ok(ids)
    }
}

impl HashBackend for Gpu {
    fn name(&self) -> String {
        format!("gpu:{}", self.adapter)
    }
    fn hash_batch(&self, chunks: &[&[u8]]) -> Res<Vec<Id>> {
        let b = self.bufs.lock().map_err(|_| "gpu: poisoned")?;
        let mut out = Vec::with_capacity(chunks.len());
        for g in groups(chunks)? {
            out.extend(self.run_group(&b, &chunks[g])?);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::{cpu_hash, pseudo_random};

    /// The GPU under test: `AIRGAP_GPU_ADAPTER` names it. Without an adapter the test is skipped
    /// with a line saying so, unless `AIRGAP_REQUIRE_GPU=1`, which makes a missing GPU a failure.
    fn gpu() -> Option<Gpu> {
        let filter = std::env::var("AIRGAP_GPU_ADAPTER").ok();
        match Gpu::new(filter.as_deref()) {
            Ok(g) => {
                eprintln!("gpu tests on adapter: {}", g.adapter);
                Some(g)
            }
            Err(e) if std::env::var("AIRGAP_REQUIRE_GPU").as_deref() == Ok("1") => {
                panic!("AIRGAP_REQUIRE_GPU=1 and {e}; adapters: {:?}", adapters())
            }
            Err(e) => {
                eprintln!("SKIPPED gpu test: {e}");
                None
            }
        }
    }

    fn check(g: &Gpu, inputs: &[Vec<u8>]) {
        let refs: Vec<&[u8]> = inputs.iter().map(Vec::as_slice).collect();
        let got = g.hash_batch(&refs).unwrap();
        assert_eq!(got.len(), inputs.len());
        for (i, (c, h)) in refs.iter().zip(&got).enumerate() {
            assert_eq!(*h, cpu_hash(c), "chunk {i} of {} bytes", c.len());
        }
    }

    #[test]
    fn layout_trees_follow_blake3() {
        // 5 leaves: (0,1) (2,3) 4 -> (01,23) 4 -> root(0123, 4)
        let c = vec![0u8; 4 * 1024 + 1];
        let l = layout(&[&c]);
        assert_eq!(l.leaves.len(), 5);
        assert_eq!(l.levels.len(), 3);
        assert_eq!(
            l.levels[0],
            vec![[0, 1, 0, 0], [2, 3, 1, 0], [4, NONE, 2, 0]]
        );
        assert_eq!(l.levels[1], vec![[0, 1, 0, 0], [2, NONE, 1, 0]]);
        assert_eq!(l.levels[2], vec![[0, 1, 0, 1]]);
        let one = layout(&[&[1u8; 1024][..], &[][..]]);
        assert_eq!(one.leaves[0][1], 1024 | ROOT_BIT);
        assert_eq!(one.leaves[1], [1024 / 16, ROOT_BIT, 0, 1]);
        assert!(one.levels.is_empty());
    }

    #[test]
    fn groups_stay_in_budget() {
        let big = vec![0u8; 4 << 20];
        let refs: Vec<&[u8]> = (0..40).map(|_| big.as_slice()).collect();
        let g = groups(&refs).unwrap();
        assert_eq!(g, vec![0..16, 16..32, 32..40]);
        let small: Vec<&[u8]> = (0..100_000).map(|_| &big[..1]).collect();
        assert!(groups(&small).unwrap().len() > 1);
        let huge = vec![0u8; (DATA_BUDGET + 1) as usize];
        assert!(groups(&[&huge]).is_err());
    }

    #[test]
    fn gpu_matches_reference_vectors() {
        if let Some(g) = gpu() {
            crate::hash::vectors::check_vectors(&g);
        }
    }

    #[test]
    fn gpu_matches_cpu_on_edge_sizes() {
        let Some(g) = gpu() else { return };
        let mut sizes = vec![
            0usize, 1, 63, 64, 65, 1023, 1024, 1025, 2047, 2048, 2049, 3072,
        ];
        for k in [4usize, 8, 16, 1024, 2048, 4096] {
            for d in [-1i64, 0, 1] {
                sizes.push((k as i64 * 1024 + d) as usize);
            }
        }
        // The chunker's maximum (4 MiB), its neighbours, and the worker's maximum (16 MiB).
        sizes.extend([(4 << 20) - 1, 4 << 20, (4 << 20) + 1, 16 << 20]);
        let inputs: Vec<Vec<u8>> = sizes
            .iter()
            .enumerate()
            .map(|(i, &n)| pseudo_random(500 + i as u64, n))
            .collect();
        check(&g, &inputs);
    }

    #[test]
    fn gpu_matches_cpu_on_random_batches() {
        let Some(g) = gpu() else { return };
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        for round in 0..4u64 {
            let inputs: Vec<Vec<u8>> = (0..200u64)
                .map(|i| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    let n = if i % 3 == 0 {
                        (x % 4096) as usize
                    } else {
                        (x % (4 << 20)) as usize
                    };
                    pseudo_random(round * 1000 + i, n)
                })
                .collect();
            check(&g, &inputs);
        }
    }

    /// `cargo test -- --ignored gpu_rate`: GB/s over 30 batches of 48 MiB.
    #[test]
    #[ignore]
    fn gpu_rate() {
        let Some(g) = gpu() else { return };
        let data = crate::hashsel::bench_chunks();
        let refs: Vec<&[u8]> = data.iter().map(Vec::as_slice).collect();
        for n in [3usize, 30] {
            let r = crate::hash::measure(&g, &refs, n).unwrap();
            eprintln!("gpu {} over {n} batches: {:.2} GB/s", g.adapter, r / 1e9);
        }
    }

    #[test]
    fn gpu_splits_a_large_batch_across_groups() {
        let Some(g) = gpu() else { return };
        // 40 chunks of 4 MiB: three dispatch groups; 70 000 one-byte chunks: two.
        let big: Vec<Vec<u8>> = (0..40).map(|i| pseudo_random(90 + i, 4 << 20)).collect();
        check(&g, &big);
        let small: Vec<Vec<u8>> = (0..70_000u32)
            .map(|i| i.to_le_bytes()[..1].to_vec())
            .collect();
        check(&g, &small);
    }
}
