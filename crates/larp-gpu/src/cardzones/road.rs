//! Temporary CNF 11a capture. LARP_CARD_TIMES=road + LARP_SUBMIT_TRACE.
//! No additional submissions or fence waits. Join packets by (group, start)
//! to X and lists by (group, address) within a flight, never by landing time.
//! Remove this mode after the GPU audit. The regular 0/1 modes keep their
//! existing semantics.
use super::{HostList, Marks, Sending};
use std::borrow::Cow;
use std::collections::HashMap;
use std::io::{self, Write};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::time::{Duration, Instant};
use windows::Win32::Graphics::Direct3D12::ID3D12CommandList;
use windows::core::Interface;

static OUT: OnceLock<SyncSender<Event>> = OnceLock::new();
static LOST: AtomicU64 = AtomicU64::new(0);
static UNAVAILABLE: AtomicU64 = AtomicU64::new(0);

/// Endpoint capture leaves normal recording, phase tracking and early-submit
/// decisions alone. Only helper lists and a sample of title boundaries are timed.
pub(crate) fn endpoints() -> bool {
    static ENDPOINTS: OnceLock<bool> = OnceLock::new();
    *ENDPOINTS.get_or_init(|| {
        std::env::var("LARP_CARD_TIMES").is_ok_and(|v| v.trim().eq_ignore_ascii_case("queues"))
    })
}

#[inline]
pub(crate) fn detailed_enabled() -> bool {
    enabled() && !endpoints()
}

pub(super) fn requested() -> bool {
    static REQUEST: OnceLock<bool> = OnceLock::new();
    *REQUEST.get_or_init(|| {
        endpoints() || std::env::var("LARP_CARD_TIMES").is_ok_and(|v| v.trim().eq_ignore_ascii_case("road"))
    })
}

#[inline]
pub(crate) fn enabled() -> bool {
    OUT.get().is_some()
}

pub(super) fn unavailable() {
    UNAVAILABLE.fetch_add(1, Relaxed);
}

pub(crate) fn init(mut path: std::ffi::OsString) {
    if !requested() || enabled() {
        return;
    }
    path.push(".gpu.tsv");
    let start = || -> io::Result<()> {
        let file = std::fs::File::create_new(&path)?;
        let (tx, rx) = mpsc::sync_channel(8192);
        std::thread::Builder::new()
            .name("cnf-gpu-road".into())
            .spawn(move || {
                if let Err(error) = write_trace(rx, io::BufWriter::with_capacity(256 * 1024, file))
                {
                    tracing::error!(%error, "GPU road trace stopped");
                }
            })?;
        let _ = OUT.set(tx);
        Ok(())
    };
    match start() {
        Ok(()) if endpoints() => tracing::info!(
            ?path, "GPU queue endpoints on, all layer lists and one in seven title frames"
        ),
        Ok(()) => tracing::info!(
            ?path,
            "GPU road trace on, all phases, full foliage and cascade pipeline detail"
        ),
        Err(error) => tracing::error!(%error, "GPU road trace unavailable"),
    }
}

// Count completed title API commands, not the number of primitives or the
// (GPU-resident) number of records consumed by a counted ExecuteIndirect.
#[derive(Default)]
pub(super) struct Counts([AtomicU32; 3]);

impl Counts {
    pub(super) fn reset(&self) {
        for c in &self.0 {
            c.store(0, Relaxed);
        }
    }
    pub(super) fn snapshot(&self) -> [u32; 3] {
        self.0.each_ref().map(|v| v.load(Relaxed))
    }
    fn add(&self, compute: bool, indirect: bool) {
        self.0[usize::from(compute)].fetch_add(1, Relaxed);
        if indirect {
            self.0[2].fetch_add(1, Relaxed);
        }
    }
}
pub(crate) fn command(list: &HostList, compute: bool, indirect: bool) {
    list.zones.counts.add(compute, indirect);
}

fn phase(scope: Option<&str>) -> Option<u32> {
    let s = scope?.strip_prefix("phase ")?;
    s.split(':').next()?.parse().ok()
}

fn detailed(scope: Option<&str>, token: u64) -> bool {
    matches!(phase(scope), Some(21 | 23..=26 | 76 | 77)) || token % 7 == 0
}

pub(crate) fn bind(list: &HostList, p: &crate::pipeline::host::HostPipeline, compute: bool) {
    // Every list retains its phase transitions and own-work boundaries.
    // Only the focus phases and a rotating sample split at each PSO change.
    if detailed(super::title_scope(), crate::frame::current()) {
        super::mark(list, p.pso.as_raw() as u64, || super::pipeline(p));
    } else {
        super::own(
            list,
            if compute {
                "phase dispatches"
            } else {
                "phase draws"
            },
        );
    }
}

pub(super) enum List<'a> {
    Title {
        list: &'a HostList,
        run: usize,
    },
    Layer {
        address: usize,
        ahead: bool,
        before: Option<usize>,
    },
    Owner,
}

struct Zone {
    phase: Option<&'static str>,
    name: Cow<'static, str>,
    end: u64,
    counts: [u32; 3],
}

enum Event {
    Packet {
        group: u64,
        start: u64,
        queue: usize,
        helper: bool,
        addresses: Vec<usize>,
    },
    Landed {
        queue: usize,
        sent: Sending,
        kind: &'static str,
        address: usize,
        list: u64,
        run: Option<usize>,
        start: u64,
        zones: Vec<Zone>,
        missed: u32,
        probe: Option<u64>,
    },
}

fn publish(out: &SyncSender<Event>, event: Event) {
    if out.try_send(event).is_err() {
        LOST.fetch_add(1, Relaxed);
    }
}

pub(crate) fn packet(queue: usize, start: u64, lists: &[Option<ID3D12CommandList>], helper: bool) {
    let Some(out) = OUT.get() else { return };
    let addresses = lists
        .iter()
        .map(|l| l.as_ref().map_or(0, |p| p.as_raw() as usize))
        .collect();
    let group = crate::submit_trace::detail::current();
    publish(
        out,
        Event::Packet {
            group,
            start,
            queue,
            helper,
            addresses,
        },
    );
}

fn delta(end: [u32; 3], start: [u32; 3]) -> [u32; 3] {
    std::array::from_fn(|i| end[i].wrapping_sub(start[i]))
}

pub(super) fn landed(queue: usize, sent: Sending, source: List<'_>, m: &Marks, ticks: &[u64]) {
    let Some(out) = OUT.get() else { return };
    if m.counters.len() != m.closed || ticks.len() < m.closed || m.closed < 2 {
        unavailable();
        return;
    }
    let (kind, address, list, run) = match source {
        List::Title { list, run } => ("title", list.list.as_raw() as usize, list.id(), Some(run)),
        List::Layer {
            address,
            ahead,
            before,
        } => (if ahead { "ahead" } else { "layer" }, address, 0, before),
        List::Owner => ("owner", 0, 0, None),
    };
    // The readback and the marks may be reused immediately on return.
    let zones = m
        .marks
        .iter()
        .enumerate()
        .map(|(i, mark)| Zone {
            phase: mark.scope,
            name: mark.name.clone(),
            end: ticks[i + 1],
            counts: delta(m.counters[i + 1], m.counters[i]),
        })
        .collect();
    publish(
        out,
        Event::Landed {
            queue,
            sent,
            kind,
            address,
            list,
            run,
            start: ticks[0],
            zones,
            missed: m.missed,
            probe: ticks.get(m.closed).copied(),
        },
    );
}

fn clean(text: &str) -> String {
    text.replace(['\t', '\r', '\n'], " ")
}

fn write_trace(rx: Receiver<Event>, mut w: impl Write) -> io::Result<()> {
    let mut hz = 0;
    // SAFETY: QueryPerformanceFrequency only writes the provided integer.
    unsafe { windows_sys::Win32::System::Performance::QueryPerformanceFrequency(&mut hz) };
    writeln!(w, "#qpc_hz\t{hz}")?;
    writeln!(w, "#X\tgroup\tstart\tqueue\thelper\taddresses_in_order...")?;
    writeln!(
        w,
        "#L\trow\tgroup\ttoken\tsubmission\tqueue\tkind\taddress\tlist\trun\twait_mask\tgpu_hz\tgpu_cal\tqpc_cal\tstart\tzones\tmissed\tprobe_end"
    )?;
    writeln!(w, "#N\tid\tname")?;
    writeln!(
        w,
        "#Z\trow\tphase\tname_id\tend\tdraws\tdispatches\tindirect"
    )?;
    writeln!(w, "#D\tlists\tdropped\tunavailable\tinvalid")?;
    w.flush()?;
    let mut names: HashMap<Cow<'static, str>, usize> = HashMap::new();
    let mut row = 0u64;
    let mut invalid = 0u64;
    let mut last = Instant::now();
    let every = Duration::from_millis(250);
    loop {
        let event = rx.recv_timeout(every);
        let closed = matches!(event, Err(mpsc::RecvTimeoutError::Disconnected));
        match event {
            Ok(Event::Packet {
                group,
                start,
                queue,
                helper,
                addresses,
            }) => {
                write!(w, "X\t{group}\t{start}\t{queue}\t{}", u8::from(helper))?;
                for p in addresses {
                    write!(w, "\t{p:x}")?;
                }
                writeln!(w)?;
            }
            Ok(Event::Landed {
                queue,
                sent,
                kind,
                address,
                list,
                run,
                start,
                zones,
                missed,
                probe,
            }) => {
                row += 1;
                let run = run.map_or(-1, |r| r as i64);
                writeln!(
                    w,
                    "L\t{row}\t{}\t{}\t{}\t{queue}\t{kind}\t{address:x}\t{list}\t{run}\t{}\t{}\t{}\t{}\t{start}\t{}\t{missed}\t{}",
                    sent.group,
                    sent.title_token,
                    sent.submission,
                    sent.behind,
                    sent.hz,
                    sent.clock,
                    sent.qpc,
                    zones.len(),
                    probe.unwrap_or_default()
                )?;
                let mut prev = start;
                for z in zones {
                    if z.end < prev || prev == 0 || sent.hz == 0 {
                        invalid += 1;
                    }
                    prev = z.end;
                    let id = if let Some(id) = names.get(z.name.as_ref()) {
                        *id
                    } else {
                        let id = names.len() + 1;
                        writeln!(w, "N\t{id}\t{}", clean(&z.name))?;
                        names.insert(z.name, id);
                        id
                    };
                    let ph = phase(z.phase).map_or(-1, i64::from);
                    let [draws, dispatches, indirect] = z.counts;
                    writeln!(
                        w,
                        "Z\t{row}\t{ph}\t{id}\t{}\t{draws}\t{dispatches}\t{indirect}",
                        z.end
                    )?;
                }
            }
            Err(_) => {}
        }
        if closed || last.elapsed() >= every {
            writeln!(
                w,
                "D\t{row}\t{}\t{}\t{invalid}",
                LOST.load(Relaxed),
                UNAVAILABLE.load(Relaxed)
            )?;
            w.flush()?;
            if closed {
                return Ok(());
            }
            last = Instant::now();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_cascades_and_foliage_retain_pipeline_names_between_samples() {
        for i in [21, 23, 24, 25, 26, 76, 77] {
            assert!(detailed(Some(&format!("phase {i}: test")), 1));
        }
        assert!(!detailed(Some("phase 230"), 1));
        assert!(detailed(Some("phase 1: lighting"), 7));
        assert!(!detailed(Some("phase 1: lighting"), 6));
        assert_eq!(phase(None), None);
        assert_eq!(phase(Some("phase 77")), Some(77));
    }

    #[test]
    fn draw_and_indirect_deltas_do_not_leak_across_marks_or_reuse() {
        let c = Counts::default();
        c.add(false, true);
        let start = c.snapshot();
        c.add(false, false);
        c.add(true, true);
        assert_eq!(delta(c.snapshot(), start), [1, 1, 1]);
        c.reset();
        assert_eq!(c.snapshot(), [0; 3]);
    }

    #[test]
    fn trace_joins_by_group_and_address_despite_reversed_landing_order() {
        let (tx, rx) = mpsc::sync_channel(8);
        for group in [33, 44] {
            tx.send(Event::Packet {
                group,
                start: group + 1,
                queue: 0,
                helper: false,
                addresses: vec![0xab],
            })
            .unwrap();
        }
        for group in [44, 33] {
            tx.send(Event::Landed {
                queue: 0,
                sent: Sending {
                    group,
                    title_token: 9,
                    submission: 12,
                    hz: 1000,
                    qpc: 10,
                    clock: 2,
                    behind: 1,
                },
                kind: "title",
                address: 0xab,
                list: 8,
                run: Some(2),
                start: 50,
                zones: vec![Zone {
                    phase: Some("phase 76: trees"),
                    name: Cow::Borrowed("pixel test"),
                    end: 65,
                    counts: [4, 0, 2],
                }],
                probe: Some(68),
                missed: 0,
            })
            .unwrap();
        }
        drop(tx);
        let mut text = Vec::new();
        write_trace(rx, &mut text).unwrap();
        let s = String::from_utf8(text).unwrap();
        assert!(s.contains("X\t33\t34\t0\t0\tab\n"));
        assert!(s.contains("L\t1\t44\t9\t12\t0\ttitle\tab\t8\t2\t1\t1000\t2\t10\t50\t1\t0\t68\n"));
        assert!(s.contains("L\t2\t33\t9\t12\t0\ttitle\tab"));
        assert_eq!(s.matches("N\t1\tpixel test\n").count(), 1);
        assert!(s.contains("Z\t2\t76\t1\t65\t4\t0\t2\n"));
    }
}
