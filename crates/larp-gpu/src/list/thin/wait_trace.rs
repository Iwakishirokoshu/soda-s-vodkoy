//! Correlate a stalled submission with the translation of the list it needed.

use crate::pipeline::{Shader, host::HostPipeline};
use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{FILETIME, HANDLE};
use windows_sys::Win32::System::Threading::{GetCurrentThread, GetCurrentThreadId, GetThreadTimes};

#[link(name = "kernel32", kind = "raw-dylib")]
unsafe extern "system" {
    fn QueryThreadCycleTime(thread: HANDLE, cycles: *mut u64) -> i32;
}

const LONG: Duration = Duration::from_millis(4);
const TARGET: &str = "larp_gpu::list::thin::wait_trace";

pub(super) fn list_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    if tracing::enabled!(target: TARGET, tracing::Level::INFO) {
        NEXT.fetch_add(1, Relaxed)
    } else {
        0
    }
}

fn cpu_sample() -> (Option<u64>, Option<u64>) {
    let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    let mut cycles = 0;
    let ticks = |value: FILETIME| (u64::from(value.dwHighDateTime) << 32) | u64::from(value.dwLowDateTime);
    // SAFETY: this thread's pseudo-handle and live out parameters.
    unsafe {
        let thread = GetCurrentThread();
        let times = GetThreadTimes(thread, &mut created, &mut exited, &mut kernel, &mut user) != 0;
        let has_cycles = QueryThreadCycleTime(thread, &mut cycles) != 0;
        (times.then(|| ticks(kernel) + ticks(user)), has_cycles.then_some(cycles))
    }
}

#[derive(Default)]
struct Activity {
    table_wait: Duration,
    max_table_wait: Duration,
    table: u32,
    close: Duration,
    execute_indirect: DriverTiming,
    set_pipeline_state: DriverTiming,
}

thread_local! {
    static ACTIVITY: RefCell<Option<Activity>> = const { RefCell::new(None) };
}

pub(super) fn start_span() -> Option<Instant> {
    ACTIVITY.with_borrow(|activity| activity.is_some().then(Instant::now))
}

pub(super) fn table_acquired(table: u32, started: Option<Instant>) {
    if let Some(started) = started {
        let elapsed = started.elapsed();
        ACTIVITY.with_borrow_mut(|activity| {
            if let Some(activity) = activity {
                activity.table_wait += elapsed;
                if elapsed > activity.max_table_wait {
                    activity.max_table_wait = elapsed;
                    activity.table = table;
                }
            }
        });
    }
}

pub(super) fn closed(started: Option<Instant>) {
    if let Some(started) = started {
        let elapsed = started.elapsed();
        ACTIVITY.with_borrow_mut(|activity| {
            if let Some(activity) = activity {
                activity.close += elapsed;
            }
        });
    }
}

#[derive(Default)]
struct DriverTiming {
    calls: u32,
    total: Duration,
    max: Duration,
    shader: Option<Arc<Shader>>,
}

pub(crate) enum DriverCall {
    ExecuteIndirect,
    SetPipelineState,
}

impl DriverCall {
    /// Time host calls only inside a traced run. Keep one shader reference per
    /// call kind, updated when a new longest call is seen.
    #[inline]
    pub(crate) fn measure(self, pipeline: &HostPipeline, call: impl FnOnce()) {
        ACTIVITY.with(|activity| {
            if activity.borrow().is_none() {
                call();
                return;
            }
            let started = Instant::now();
            call();
            let elapsed = started.elapsed();
            if let Some(activity) = activity.borrow_mut().as_mut() {
                let timing = match self {
                    Self::ExecuteIndirect => &mut activity.execute_indirect,
                    Self::SetPipelineState => &mut activity.set_pipeline_state,
                };
                timing.calls += 1;
                timing.total += elapsed;
                if timing.calls == 1 || elapsed > timing.max {
                    timing.max = elapsed;
                    // Report the pixel shader for graphics when present, or
                    // the first stage (including compute-only pipelines).
                    timing.shader = pipeline
                        .stages
                        .iter()
                        .find(|stage| stage.shader.stage == "pixel")
                        .or_else(|| pipeline.stages.first())
                        .map(|stage| Arc::clone(&stage.shader));
                }
            }
        });
    }
}

pub(super) struct Run {
    started: Instant,
    qpc_start: u64,
    cpu_start: (Option<u64>, Option<u64>),
    previous: Option<Activity>,
}

impl Run {
    pub(super) fn start() -> Self {
        Self {
            started: Instant::now(),
            qpc_start: crate::queue::system_timestamp(),
            cpu_start: cpu_sample(),
            previous: ACTIVITY.with(|activity| activity.replace(Some(Activity::default()))),
        }
    }

    pub(super) fn report(self, list: u64, chunks: u64, done: bool, worker: bool) {
        let wall = self.started.elapsed();
        let activity = ACTIVITY.with(|activity| activity.replace(self.previous)).unwrap_or_default();
        if wall < LONG {
            return;
        }
        let (cpu, cycles) = cpu_sample();
        let cpu_ms = cpu.zip(self.cpu_start.0).map(|(end, start)| end.saturating_sub(start) as f64 / 10_000.0);
        let cpu_cycles = cycles.zip(self.cpu_start.1).map(|(end, start)| end.saturating_sub(start));
        let indirect = &activity.execute_indirect;
        let pso = &activity.set_pipeline_state;
        tracing::info!(
            target: TARGET,
            list, thread = unsafe { GetCurrentThreadId() }, worker, chunks, done,
            qpc_start = self.qpc_start, qpc_end = crate::queue::system_timestamp(),
            wall_ms = ms(wall), cpu_ms, cpu_cycles,
            table_wait_ms = ms(activity.table_wait), max_table_wait_ms = ms(activity.max_table_wait),
            table = activity.table, close_ms = ms(activity.close),
            execute_indirect_calls = indirect.calls,
            execute_indirect_ms = ms(indirect.total), execute_indirect_max_ms = ms(indirect.max),
            execute_indirect_max_shader = indirect.shader.as_ref().map(|shader| shader.hash.as_str()),
            execute_indirect_max_stage = indirect.shader.as_ref().map(|shader| shader.stage),
            set_pipeline_state_calls = pso.calls,
            set_pipeline_state_ms = ms(pso.total), set_pipeline_state_max_ms = ms(pso.max),
            set_pipeline_state_max_shader = pso.shader.as_ref().map(|shader| shader.hash.as_str()),
            set_pipeline_state_max_stage = pso.shader.as_ref().map(|shader| shader.stage),
            "deferred list translation"
        );
    }
}

#[derive(Clone, Copy, Default)]
struct Wait {
    list: u64,
    elapsed: Duration,
    checks: u32,
}

#[derive(Default)]
pub(super) struct BatchWait {
    current: Wait,
    longest: Wait,
}

impl BatchWait {
    pub(super) fn add(&mut self, list: u64, elapsed: Duration) {
        if self.current.list != list {
            if self.current.elapsed > self.longest.elapsed {
                self.longest = self.current;
            }
            self.current = Wait { list, ..Wait::default() };
        }
        self.current.elapsed += elapsed;
        self.current.checks += 1;
    }
}

impl Drop for BatchWait {
    fn drop(&mut self) {
        let wait = if self.current.elapsed > self.longest.elapsed { self.current } else { self.longest };
        if wait.elapsed >= LONG {
            tracing::info!(
                target: TARGET, list = wait.list, wait_ms = ms(wait.elapsed), checks = wait.checks,
                title_token = crate::frame::current(), qpc_end = crate::queue::system_timestamp(),
                "longest deferred list wait in submission"
            );
        }
    }
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1_000.0
}
