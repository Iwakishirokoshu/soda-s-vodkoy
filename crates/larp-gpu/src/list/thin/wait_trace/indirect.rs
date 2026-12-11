//! Optional LARP_INDIRECT_TRACE=<new file>. One writer, bounded reusable buffers.
//! All compute dispatches (including fast lists) and graphics calls >=20 us.
//! Raw COM identities are for equality within overlapping intervals only.
//! No COM objects cross the thread boundary. No driver queries or GPU reads.

use super::{DriverCall, HostPipeline, TARGET};
use std::io::{self, BufWriter, Write};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::time::{Duration, Instant};
use windows::core::Interface;

// File header: CNFEI001, QPC frequency. Each batch: 8 u64s then n rows.
// Little-endian, shader hash in the final 16 bytes as printed in the log.
type Row = [[u8; 8]; 14];
type Buffer = Vec<Row>;
const ROWS: usize = 2048;
const MAX_BYTES: u64 = 4 * 1024 * 1024 * 1024;
static WRITER: OnceLock<Writer> = OnceLock::new();
static DROPPED: AtomicU64 = AtomicU64::new(0);
static STOPPED: AtomicBool = AtomicBool::new(false);

struct Writer {
    tx: SyncSender<Batch>,
    hz: u64,
}

struct Batch {
    header: [u64; 8],
    rows: Buffer,
    recycle: SyncSender<Buffer>,
}

// One pool per producer. The writer returns each buffer to its own thread.
// No waiting on a slow disk, no growth on a large list.
thread_local! {
    static POOL: (SyncSender<Buffer>, Receiver<Buffer>) = {
        let (tx, rx) = mpsc::sync_channel(12);
        for _ in 0..12 {
            let _ = tx.try_send(Vec::with_capacity(ROWS));
        }
        (tx, rx)
    };
}

pub(super) fn start() {
    let Some(path) = std::env::var_os("LARP_INDIRECT_TRACE").filter(|p| !p.is_empty()) else {
        return;
    };
    let mut hz = 0;
    // SAFETY: valid output pointer.
    unsafe { windows_sys::Win32::System::Performance::QueryPerformanceFrequency(&mut hz) };
    if hz <= 0 {
        tracing::warn!(target: TARGET, "indirect trace: QPC unavailable");
        return;
    }
    let open = || -> io::Result<Writer> {
        let mut file = std::fs::File::create_new(&path)?;
        file.write_all(b"CNFEI001")?;
        file.write_all(&hz.to_le_bytes())?;
        let (tx, rx) = mpsc::sync_channel(128);
        std::thread::Builder::new()
            .name("cnf-indirect-log".into())
            .spawn(move || {
                if let Err(e) = write_batches(BufWriter::with_capacity(512 * 1024, file), rx) {
                    tracing::warn!(target: TARGET, error = %e, "indirect trace stopped");
                }
                STOPPED.store(true, Relaxed);
            })?;
        Ok(Writer { tx, hz: hz as u64 })
    };
    match open() {
        Ok(writer) => {
            let _ = WRITER.set(writer);
            tracing::info!(target: TARGET, ?path, hz, "indirect trace enabled");
        }
        Err(e) => tracing::warn!(target: TARGET, ?path, error = %e, "cannot start indirect trace"),
    }
}

fn write_batches(mut out: impl Write, rx: Receiver<Batch>) -> io::Result<()> {
    let mut bytes = 16u64;
    let mut rows = 0u64;
    let mut report = Instant::now();
    loop {
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(mut b) => {
                let body = b.rows.as_flattened().as_flattened();
                let next = bytes + 64 + body.len() as u64;
                if next > MAX_BYTES {
                    out.flush()?;
                    tracing::warn!(target: TARGET, rows, bytes, dropped = DROPPED.load(Relaxed), "indirect trace full");
                    return Ok(());
                }
                out.write_all(b.header.map(u64::to_le_bytes).as_flattened())?;
                out.write_all(body)?;
                bytes = next;
                rows += b.rows.len() as u64;
                b.rows.clear();
                let _ = b.recycle.try_send(b.rows);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => out.flush()?,
            Err(mpsc::RecvTimeoutError::Disconnected) => return out.flush(),
        }
        if report.elapsed() >= Duration::from_secs(5) {
            out.flush()?;
            tracing::info!(target: TARGET, rows, bytes, dropped = DROPPED.load(Relaxed), "indirect trace progress");
            report = Instant::now();
        }
    }
}

pub(super) struct Capture {
    writer: &'static Writer,
    rows: Option<Buffer>,
    lost: u64,
}

impl Capture {
    pub(super) fn new() -> Option<Self> {
        let writer = WRITER.get()?;
        if STOPPED.load(Relaxed) {
            return None;
        }
        Some(Self {
            writer,
            rows: POOL.with(|(_, rx)| rx.try_recv().ok()),
            lost: 0,
        })
    }

    pub(super) fn record(
        &mut self,
        call: &DriverCall<'_>,
        p: &HostPipeline,
        begin: u64,
        end: u64,
    ) -> Duration {
        let ticks = end.saturating_sub(begin);
        let elapsed = if self.writer.hz == 10_000_000 {
            Duration::from_nanos(ticks.saturating_mul(100))
        } else {
            Duration::from_secs_f64(ticks as f64 / self.writer.hz as f64)
        };
        let DriverCall::ExecuteIndirect {
            signature,
            args,
            offset,
            count,
            count_offset,
            kind,
            stride,
            max,
        } = *call
        else {
            return elapsed;
        };
        if !p.compute && elapsed < Duration::from_micros(20) {
            return elapsed;
        }
        let Some(rows) = self.rows.as_mut().filter(|v| v.len() < ROWS) else {
            self.lost += 1;
            return elapsed;
        };
        let mut row = [
            begin,
            end,
            args.as_raw() as u64,
            offset,
            count.map_or(0, |c| c.as_raw() as u64),
            count_offset,
            signature.as_raw() as u64,
            p.pso.as_raw() as u64,
            p.root.as_raw() as u64,
            kind as u64,
            stride as u64,
            max as u64,
            0,
            0,
        ]
        .map(u64::to_le_bytes);
        let stage = if p.compute {
            p.stages.first()
        } else {
            p.stages
                .iter()
                .find(|s| s.shader.stage == "pixel")
                .or_else(|| p.stages.first())
        };
        if let Some(hash) = stage.and_then(|s| s.shader.hash.as_bytes().get(..16)) {
            row[12..].as_flattened_mut().copy_from_slice(hash);
        }
        rows.push(row);
        elapsed
    }

    pub(super) fn finish(
        self,
        list: u64,
        worker: bool,
        start: u64,
        end: u64,
        chunks: u64,
        calls: u32,
    ) {
        if self.lost > 0 {
            DROPPED.fetch_add(self.lost, Relaxed);
        }
        let Some(rows) = self.rows else { return };
        POOL.with(|(recycle, _)| {
            if rows.is_empty() {
                let _ = recycle.try_send(rows);
                return;
            }
            // SAFETY: GetCurrentThreadId has no preconditions.
            let tid = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
            let header = [
                list,
                tid as u64,
                worker as u64,
                start,
                end,
                chunks,
                calls as u64,
                rows.len() as u64,
            ];
            let batch = Batch {
                header,
                rows,
                recycle: recycle.clone(),
            };
            if let Err(err) = self.writer.tx.try_send(batch) {
                let mut b = match err {
                    mpsc::TrySendError::Full(b) | mpsc::TrySendError::Disconnected(b) => b,
                };
                DROPPED.fetch_add(b.rows.len() as u64, Relaxed);
                b.rows.clear();
                let _ = recycle.try_send(b.rows);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_batches_keep_raw_timestamps_and_return_storage() {
        let (tx, rx) = mpsc::sync_channel(2);
        let (recycle, free) = mpsc::sync_channel(2);
        for id in [21, 22] {
            let mut row = [[0u8; 8]; 14];
            row[0] = 1234567890123u64.to_le_bytes();
            row[12..]
                .as_flattened_mut()
                .copy_from_slice(b"6c86597c4a6c9c5a");
            let header = [id, 99, 1, 1234567890000, 1234567891000, 29, 1, 1];
            tx.try_send(Batch {
                header,
                rows: vec![row],
                recycle: recycle.clone(),
            })
            .unwrap();
        }
        drop(tx);
        let mut bytes = vec![];
        write_batches(&mut bytes, rx).unwrap();
        assert_eq!(bytes.len(), 2 * (64 + 112));
        for (i, batch) in bytes.chunks_exact(176).enumerate() {
            assert_eq!(batch[0..8], (21 + i as u64).to_le_bytes());
            assert_eq!(batch[64..72], 1234567890123u64.to_le_bytes());
            assert_eq!(&batch[160..176], b"6c86597c4a6c9c5a");
            assert!(free.try_recv().unwrap().is_empty());
        }
    }
}
