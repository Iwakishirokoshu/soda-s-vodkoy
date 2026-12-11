//! CPU spans between native Presents and the graphics fence for each Present.

use std::mem;
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D12::ID3D12Fence;

const THRESHOLD: Duration = Duration::from_millis(35);

pub(crate) fn enabled() -> bool {
    tracing::enabled!(target: "larp_gpu::long_frame", tracing::Level::INFO)
}

pub(crate) fn start() -> Option<Instant> {
    enabled().then(Instant::now)
}

#[derive(Default)]
struct Span {
    count: u64,
    total: Duration,
    max: Duration,
}

impl Span {
    const EMPTY: Self = Self {
        count: 0,
        total: Duration::ZERO,
        max: Duration::ZERO,
    };

    fn add(&mut self, elapsed: Duration) {
        self.count += 1;
        self.total += elapsed;
        self.max = self.max.max(elapsed);
    }

    fn add_since(&mut self, started: Option<Instant>) {
        if let Some(started) = started {
            self.add(started.elapsed());
        }
    }

    fn merge(&mut self, other: Self) {
        self.count += other.count;
        self.total += other.total;
        self.max = self.max.max(other.max);
    }
}

#[derive(Default)]
struct BatchSpans {
    ready: Span,
    local_record: Span,
    worker_wait: Span,
}

impl BatchSpans {
    const EMPTY: Self = Self {
        ready: Span::EMPTY,
        local_record: Span::EMPTY,
        worker_wait: Span::EMPTY,
    };

    fn merge(&mut self, other: Self) {
        self.ready.merge(other.ready);
        self.local_record.merge(other.local_record);
        self.worker_wait.merge(other.worker_wait);
    }
}

/// Accumulate on the submitting thread and publish once when the batch ends.
/// Timing the READY lock must never acquire the frame trace's lock under READY.
pub(crate) struct BatchTiming {
    started: Option<Instant>,
    spans: BatchSpans,
}

impl BatchTiming {
    pub(crate) fn new() -> Self {
        Self { started: start(), spans: BatchSpans::EMPTY }
    }

    pub(crate) fn start_span(&self) -> Option<Instant> {
        self.started.map(|_| Instant::now())
    }

    pub(crate) fn ready_acquired(&mut self, started: Option<Instant>) {
        self.spans.ready.add_since(started);
    }

    pub(crate) fn local_recorded(&mut self, started: Option<Instant>) {
        self.spans.local_record.add_since(started);
    }

    pub(crate) fn worker_wait_ended(&mut self, started: Option<Instant>) {
        self.spans.worker_wait.add_since(started);
    }
}

impl Drop for BatchTiming {
    fn drop(&mut self) {
        if let Some(started) = self.started {
            let elapsed = started.elapsed();
            let mut timeline = TIMELINE.lock().unwrap_or_else(|e| e.into_inner());
            timeline.work.finish_batch.add(elapsed);
            timeline.work.batch_spans.merge(mem::take(&mut self.spans));
        }
    }
}

#[derive(Default)]
struct Work {
    reflex_sleep: Span,
    title_fence: Span,
    pipeline_wait: Span,
    origin_wait: Span,
    present_setup: Span,
    prepare: Span,
    enqueue: Span,
    sync_wait: Span,
    lists: usize,
    execute: Span,
    deferred_lists: Span,
    finish_batch: Span,
    batch_spans: BatchSpans,
    submit_lock: Span,
    queue_after_send: Span,
    relay_wait: Span,
    longest_relay_reason: Option<&'static str>,
}

pub(crate) enum CpuSpan {
    Execute,
    DeferredLists,
    SubmitLock,
    QueueAfterSend,
    ReflexSleep,
    TitleFence,
    PipelineWait,
    OriginWait,
    PresentSetup,
}

pub(crate) struct CpuTimer {
    span: CpuSpan,
    started: Instant,
}

pub(crate) fn scope(span: CpuSpan) -> Option<CpuTimer> {
    start().map(|started| CpuTimer { span, started })
}

impl Drop for CpuTimer {
    fn drop(&mut self) {
        let elapsed = self.started.elapsed();
        let mut timeline = TIMELINE.lock().unwrap_or_else(|e| e.into_inner());
        let work = &mut timeline.work;
        match self.span {
            CpuSpan::Execute => &mut work.execute,
            CpuSpan::DeferredLists => &mut work.deferred_lists,
            CpuSpan::SubmitLock => &mut work.submit_lock,
            CpuSpan::QueueAfterSend => &mut work.queue_after_send,
            CpuSpan::ReflexSleep => &mut work.reflex_sleep,
            CpuSpan::TitleFence => &mut work.title_fence,
            CpuSpan::PipelineWait => &mut work.pipeline_wait,
            CpuSpan::OriginWait => &mut work.origin_wait,
            CpuSpan::PresentSetup => &mut work.present_setup,
        }
        .add(elapsed);
    }
}

impl Work {
    fn relay_wait(&mut self, reason: &'static str, elapsed: Duration) {
        if self.longest_relay_reason.is_none() || elapsed > self.relay_wait.max {
            self.longest_relay_reason = Some(reason);
        }
        self.relay_wait.add(elapsed);
    }
}

#[derive(Default)]
struct Timeline {
    last_present: Option<Instant>,
    work: Work,
}

impl Timeline {
    fn present(&mut self, now: Instant, sample_normal: bool) -> Option<(Duration, Work)> {
        let previous = self.last_present.replace(now);
        let work = mem::take(&mut self.work);
        let interval = now.checked_duration_since(previous?)?;
        (interval >= THRESHOLD || sample_normal).then_some((interval, work))
    }
}

static TIMELINE: Mutex<Timeline> = Mutex::new(Timeline {
    last_present: None,
    work: Work {
        reflex_sleep: Span::EMPTY,
        title_fence: Span::EMPTY,
        pipeline_wait: Span::EMPTY,
        origin_wait: Span::EMPTY,
        present_setup: Span::EMPTY,
        prepare: Span::EMPTY,
        enqueue: Span::EMPTY,
        sync_wait: Span::EMPTY,
        lists: 0,
        execute: Span::EMPTY,
        deferred_lists: Span::EMPTY,
        finish_batch: Span::EMPTY,
        batch_spans: BatchSpans::EMPTY,
        submit_lock: Span::EMPTY,
        queue_after_send: Span::EMPTY,
        relay_wait: Span::EMPTY,
        longest_relay_reason: None,
    },
});

pub(crate) fn submission(started: Instant, enqueue: Instant, lists: usize) {
    let elapsed = enqueue.elapsed();
    let mut timeline = TIMELINE.lock().unwrap_or_else(|e| e.into_inner());
    timeline.work.prepare.add(enqueue - started);
    timeline.work.enqueue.add(elapsed);
    timeline.work.lists += lists;
}

pub(crate) fn sync_wait(started: Instant) {
    let elapsed = started.elapsed();
    TIMELINE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .work
        .sync_wait
        .add(elapsed);
}

pub(crate) fn relay_wait(reason: &'static str, elapsed: Duration) {
    TIMELINE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .work
        .relay_wait(reason, elapsed);
}

// Keep the fast Present path independent of the monitor. The one observer
// waits for the existing graphics fence without inserting GPU work or
// taking a submission lock. It retains at most eight pending observations.
#[derive(Default)]
struct Observation {
    present: Option<(u64, Instant)>,
    completion: Option<Completion>,
}

struct Completion {
    at: Instant,
    already_complete: bool,
    valid: bool,
}

pub(crate) struct Graphics {
    fence_value: u64,
    handed_off: Instant,
    observation: Mutex<Observation>,
}

struct Probe {
    fence: ID3D12Fence,
    graphics: Arc<Graphics>,
}

static OBSERVER: OnceLock<Option<SyncSender<Probe>>> = OnceLock::new();

pub(crate) fn graphics(fence: &ID3D12Fence, fence_value: u64) -> Option<Arc<Graphics>> {
    if fence_value == 0 {
        return None;
    }
    let sender = OBSERVER
        .get_or_init(|| {
            let (sender, receiver) = mpsc::sync_channel::<Probe>(8);
            std::thread::Builder::new()
                .name("long frame graphics".into())
                .spawn(move || {
                    for Probe { fence, graphics } in receiver {
                        // SAFETY: this is a clone of the rendering queue's
                        // fence. A null handle waits only on this observer.
                        let done = unsafe { fence.GetCompletedValue() };
                        let already_complete = done >= graphics.fence_value;
                        let signalled = already_complete
                            || unsafe {
                                fence
                                    .SetEventOnCompletion(graphics.fence_value, HANDLE::default())
                                    .is_ok()
                            };
                        let at = Instant::now();
                        // D3D12 returns MAX for a removed device.
                        let valid = signalled && unsafe { fence.GetCompletedValue() } != u64::MAX;
                        let completion = Completion {
                            at,
                            already_complete,
                            valid,
                        };
                        let mut observation = graphics
                            .observation
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        if let Some((frame, present_end)) = observation.present.take() {
                            drop(observation);
                            graphics.report(frame, present_end, completion);
                        } else {
                            observation.completion = Some(completion);
                        }
                    }
                })
                .ok()?;
            Some(sender)
        })
        .as_ref()?;
    let graphics = Arc::new(Graphics {
        fence_value,
        handed_off: Instant::now(),
        observation: Mutex::default(),
    });
    sender
        .try_send(Probe {
            fence: fence.clone(),
            graphics: graphics.clone(),
        })
        .ok()?;
    Some(graphics)
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1_000.0
}

fn qpc_frequency() -> i64 {
    static FREQUENCY: OnceLock<i64> = OnceLock::new();
    *FREQUENCY.get_or_init(|| {
        let mut frequency = 0;
        // SAFETY: frequency is a valid out parameter.
        unsafe { windows_sys::Win32::System::Performance::QueryPerformanceFrequency(&mut frequency) };
        frequency
    })
}

impl Graphics {
    fn report(&self, frame: u64, present_end: Instant, completion: Completion) {
        if completion.valid {
            let relative = match completion.at.checked_duration_since(present_end) {
                Some(after) => ms(after),
                None => -ms(present_end - completion.at),
            };
            tracing::info!(
                target: "larp_gpu::long_frame",
                reflex_frame = frame,
                graphics_fence = self.fence_value,
                graphics_from_handoff_ms = ms(completion.at - self.handed_off),
                graphics_relative_to_present_end_ms = relative,
                already_complete_at_observer = completion.already_complete,
                "long frame graphics completion"
            );
        } else {
            tracing::info!(
                target: "larp_gpu::long_frame", reflex_frame = frame,
                graphics_fence = self.fence_value, "long frame graphics completion unavailable"
            );
        }
    }
}

pub(crate) fn present(frame: u64, end: Instant, qpc_end: u64, call: Duration, graphics: Option<Arc<Graphics>>) {
    let sample = TIMELINE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .present(end, frame.is_multiple_of(120));
    let Some((interval, work)) = sample else {
        return;
    };
    // Work is attributed when its span ends. These are elapsed times on the
    // submitting threads, which can overlap or straddle a Present boundary.
    tracing::info!(
        target: "larp_gpu::long_frame",
        reflex_frame = frame, frame_ms = ms(interval), present_ms = ms(call),
        between_present_calls_ms = ms(interval.saturating_sub(call)),
        title_token = crate::frame::current(), qpc_end, qpc_hz = qpc_frequency(), spike = interval >= THRESHOLD,
        reflex_sleep_ms = ms(work.reflex_sleep.total), reflex_sleep_max_ms = ms(work.reflex_sleep.max),
        title_fence_ms = ms(work.title_fence.total), title_fence_max_ms = ms(work.title_fence.max),
        pipeline_wait_ms = ms(work.pipeline_wait.total), pipeline_wait_max_ms = ms(work.pipeline_wait.max),
        origin_wait_ms = ms(work.origin_wait.total), origin_wait_max_ms = ms(work.origin_wait.max),
        present_setup_ms = ms(work.present_setup.total), present_setup_max_ms = ms(work.present_setup.max),
        prepare_count = work.prepare.count, prepare_ms = ms(work.prepare.total),
        prepare_max_ms = ms(work.prepare.max), lists = work.lists,
        enqueue_ms = ms(work.enqueue.total), enqueue_max_ms = ms(work.enqueue.max),
        sync_wait_count = work.sync_wait.count, sync_wait_ms = ms(work.sync_wait.total),
        sync_wait_max_ms = ms(work.sync_wait.max),
        graphics_fence = graphics.as_ref().map(|g| g.fence_value),
        "long frame CPU timings"
    );
    // The full Execute includes deferred lists and its own queue waits.
    // finish_batch is a subset of deferred_lists. A post-send queue wait
    // can also appear in relay_wait if waiting for the relay was necessary.
    tracing::info!(
        target: "larp_gpu::long_frame",
        reflex_frame = frame,
        execute_count = work.execute.count, execute_ms = ms(work.execute.total),
        execute_max_ms = ms(work.execute.max),
        deferred_lists_count = work.deferred_lists.count, deferred_lists_ms = ms(work.deferred_lists.total),
        deferred_lists_max_ms = ms(work.deferred_lists.max),
        finish_batch_count = work.finish_batch.count, finish_batch_ms = ms(work.finish_batch.total),
        finish_batch_max_ms = ms(work.finish_batch.max),
        batch_ready_count = work.batch_spans.ready.count, batch_ready_ms = ms(work.batch_spans.ready.total),
        batch_ready_max_ms = ms(work.batch_spans.ready.max),
        batch_local_record_count = work.batch_spans.local_record.count,
        batch_local_record_ms = ms(work.batch_spans.local_record.total),
        batch_local_record_max_ms = ms(work.batch_spans.local_record.max),
        batch_worker_wait_count = work.batch_spans.worker_wait.count,
        batch_worker_wait_ms = ms(work.batch_spans.worker_wait.total),
        batch_worker_wait_max_ms = ms(work.batch_spans.worker_wait.max),
        submit_lock_count = work.submit_lock.count, submit_lock_ms = ms(work.submit_lock.total),
        submit_lock_max_ms = ms(work.submit_lock.max),
        queue_after_send_count = work.queue_after_send.count, queue_after_send_ms = ms(work.queue_after_send.total),
        queue_after_send_max_ms = ms(work.queue_after_send.max),
        relay_wait_count = work.relay_wait.count, relay_wait_ms = ms(work.relay_wait.total),
        relay_wait_max_ms = ms(work.relay_wait.max), relay_wait_max_reason = work.longest_relay_reason,
        "long frame Execute timings"
    );
    if let Some(graphics) = graphics {
        let mut observation = graphics
            .observation
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(completion) = observation.completion.take() {
            drop(observation);
            graphics.report(frame, end, completion);
        } else {
            observation.present = Some((frame, end));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_spans_keep_independent_totals_and_maxima_until_present() {
        let mut timeline = Timeline::default();
        let start = Instant::now();
        timeline.present(start, false);

        let mut first = BatchSpans::EMPTY;
        first.ready.add(Duration::from_micros(20));
        first.local_record.add(Duration::from_millis(6));
        timeline.work.batch_spans.merge(first);

        let mut second = BatchSpans::EMPTY;
        second.ready.add(Duration::from_micros(30));
        second.worker_wait.add(Duration::from_millis(8));
        timeline.work.batch_spans.merge(second);

        let (_, work) = timeline.present(start + THRESHOLD, false).unwrap();
        assert_eq!(work.batch_spans.ready.count, 2);
        assert_eq!(work.batch_spans.ready.total, Duration::from_micros(50));
        assert_eq!(work.batch_spans.ready.max, Duration::from_micros(30));
        assert_eq!(work.batch_spans.local_record.total, Duration::from_millis(6));
        assert_eq!(work.batch_spans.worker_wait.total, Duration::from_millis(8));
        assert_eq!(timeline.work.batch_spans.worker_wait.count, 0);
    }

    #[test]
    fn presents_clear_work_even_for_short_intervals() {
        let mut timeline = Timeline::default();
        let start = Instant::now();
        assert!(timeline.present(start, false).is_none());
        timeline.work.pipeline_wait.add(Duration::from_millis(2));
        assert!(
            timeline
                .present(start + Duration::from_millis(16), false)
                .is_none()
        );
        timeline.work.pipeline_wait.add(Duration::from_millis(3));
        timeline.work.pipeline_wait.add(Duration::from_millis(5));
        let (interval, work) = timeline.present(start + Duration::from_millis(51), false).unwrap();
        assert_eq!(interval, THRESHOLD);
        assert_eq!(work.pipeline_wait.count, 2);
        assert_eq!(work.pipeline_wait.total, Duration::from_millis(8));
        assert_eq!(work.pipeline_wait.max, Duration::from_millis(5));
        assert_eq!(timeline.work.pipeline_wait.count, 0);
        let (interval, work) = timeline.present(start + Duration::from_millis(67), true).unwrap();
        assert_eq!(interval, Duration::from_millis(16));
        assert_eq!(work.pipeline_wait.count, 0);
    }

    #[test]
    fn relay_reason_belongs_to_the_longest_wait_in_this_interval() {
        let mut timeline = Timeline::default();
        let start = Instant::now();
        timeline.present(start, false);
        timeline.work.relay_wait("read", Duration::from_millis(6));
        timeline.work.relay_wait("limit", Duration::from_millis(9));
        timeline.work.relay_wait("fence", Duration::from_millis(3));
        let (_, work) = timeline.present(start + THRESHOLD, false).unwrap();
        assert_eq!(work.relay_wait.count, 3);
        assert_eq!(work.relay_wait.total, Duration::from_millis(18));
        assert_eq!(work.relay_wait.max, Duration::from_millis(9));
        assert_eq!(work.longest_relay_reason, Some("limit"));
        assert_eq!(timeline.work.longest_relay_reason, None);
    }
}
