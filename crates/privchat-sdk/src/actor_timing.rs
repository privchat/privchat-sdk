//! Optional local diagnostics for foreground RPC queueing. Do not retain
//! command data or identifiers. Each actor owns its own recent work intervals.
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

// Only the opt-in foreground RPC probe uses this worker. Keep diagnostic
// stderr I/O off the actor while preserving sample order and a hard bound.
pub(super) struct RpcLog {
    sender: Option<std::sync::mpsc::SyncSender<String>>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl RpcLog {
    pub(super) fn new() -> Self {
        Self::with_writer(std::io::stderr())
    }

    fn with_writer(mut out: impl std::io::Write + Send + 'static) -> Self {
        let (tx, rx) = std::sync::mpsc::sync_channel::<String>(256);
        let worker = std::thread::Builder::new()
            .name("rpc-timing".into())
            .spawn(move || {
                for line in rx {
                    if out.write_all(line.as_bytes()).is_err() {
                        break;
                    }
                }
                let _ = out.flush();
            })
            .ok();
        Self {
            sender: Some(tx),
            worker,
        }
    }

    pub(super) fn record(&self, head: bool, queue: u128, elapsed: u128) {
        let kind = if head { "head" } else { "submit" };
        let line = format!("timeline_rpc {kind} {queue} {elapsed}\n");
        if let Err(e) = self.sender.as_ref().unwrap().send(line) {
            use std::io::Write;
            let _ = std::io::stderr().write_all(e.0.as_bytes());
        }
    }
}

impl Drop for RpcLog {
    fn drop(&mut self) {
        drop(self.sender.take());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Work {
    Inbound,
    Repair,
    Health,
    Sync,
    Reconnect,
    Command,
    Timeline,
    Pending,
    Receipt,
    Rpc,
    Cleanup,
    AntiEntropy,
    Outbox,
}
const WINDOW: usize = 128;

#[derive(Default)]
pub(super) struct History(VecDeque<(Work, Instant, Instant)>);

impl History {
    pub(super) fn start(&mut self, work: Work) -> Interval<'_> {
        Interval {
            history: self,
            work,
            start: Instant::now(),
        }
    }

    fn record(&mut self, work: Work, start: Instant, end: Instant) {
        if self.0.len() == WINDOW {
            self.0.pop_front();
        }
        self.0.push_back((work, start, end));
    }

    fn overlap(&self, queued: Instant, now: Instant) -> [Duration; 14] {
        let mut totals = [Duration::ZERO; 14];
        let mut remaining = now.saturating_duration_since(queued);
        for &(work, start, end) in self.0.iter().rev() {
            if end <= queued {
                break;
            }
            let elapsed = end.min(now).saturating_duration_since(start.max(queued));
            totals[work as usize] += elapsed;
            remaining = remaining.saturating_sub(elapsed);
        }
        // Includes scheduling, uninstrumented time and evicted intervals.
        totals[13] = remaining;
        totals
    }

    pub(super) fn report(&self, queued: Instant, head: bool) {
        let now = Instant::now();
        if now.saturating_duration_since(queued) < Duration::from_millis(100) {
            return;
        }
        let [inbound, repair, health, sync, reconnect, command, timeline, pending, receipt, rpc, cleanup, anti_entropy, outbox, other] =
            self.overlap(queued, now).map(|d| d.as_micros());
        eprintln!(
            "timeline_wait {} {inbound} {repair} {health} {sync} {reconnect} {command} {other} {timeline} {pending} {receipt} {rpc} {cleanup} {anti_entropy} {outbox}",
            if head { "head" } else { "submit" }
        );
    }
}

pub(super) struct Interval<'a> {
    history: &'a mut History,
    work: Work,
    start: Instant,
}

// Scope only the inbound handler. Child intervals are serial leaf awaits,
// never nested. Do not charge the enclosing frame for the same time twice.
tokio::task_local! {
    static STEPS: std::cell::RefCell<History>;
}

pub(super) struct Step(Work, Instant);

pub(super) fn step(work: Work) -> Option<Step> {
    STEPS.try_with(|_| Step(work, Instant::now())).ok()
}

impl Drop for Step {
    fn drop(&mut self) {
        let _ = STEPS.try_with(|steps| {
            steps.borrow_mut().record(self.0, self.1, Instant::now());
        });
    }
}

impl Interval<'_> {
    pub(super) fn switch(&mut self, next: Work) {
        let now = Instant::now();
        self.history.record(self.work, self.start, now);
        self.start = now;
        self.work = next;
    }

    fn merge(&mut self, steps: History) {
        for (work, start, end) in steps.0 {
            if self.start < start {
                self.history.record(self.work, self.start, start);
            }
            self.history
                .record(work, start.max(self.start), end.max(self.start));
            self.start = self.start.max(end);
        }
    }

    pub(super) async fn inbound<F: std::future::Future>(&mut self, future: F) -> F::Output {
        STEPS
            .scope(Default::default(), async {
                let result = future.await;
                self.merge(STEPS.with(|steps| steps.take()));
                result
            })
            .await
    }
}

impl Drop for Interval<'_> {
    fn drop(&mut self) {
        self.history.record(self.work, self.start, Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn foreground_samples_drain_in_order() {
        use std::sync::{Arc, Mutex};
        #[derive(Clone, Default)]
        struct Sink(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Sink {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let sink = Sink::default();
        let log = RpcLog::with_writer(sink.clone());
        let mut expected = String::new();
        for i in 0..512 {
            log.record(true, i, 1);
            log.record(false, i, 2);
            expected.push_str(&format!(
                "timeline_rpc head {i} 1\ntimeline_rpc submit {i} 2\n"
            ));
        }
        drop(log);
        assert_eq!(sink.0.lock().unwrap().as_slice(), expected.as_bytes());
    }

    #[test]
    fn split_frame_counts_only_the_overlapping_part_of_each_leaf() {
        let mut history = History::default();
        let start = Instant::now();
        let at = |n| start + Duration::from_millis(n);
        let mut steps = History::default();
        steps.record(Work::Timeline, at(4), at(20));
        steps.record(Work::Rpc, at(24), at(40));
        let mut frame = history.start(Work::Inbound);
        frame.start = start;
        frame.merge(steps);
        assert_eq!(
            frame.history.overlap(at(15), at(30)).map(|d| d.as_millis()),
            [4, 0, 0, 0, 0, 0, 5, 0, 0, 6, 0, 0, 0, 0]
        );
    }

    #[test]
    fn only_charge_work_overlapping_the_wait() {
        let mut history = History::default();
        let start = Instant::now();
        let at = |n| start + Duration::from_millis(n);
        history.record(Work::Sync, start, at(30));
        history.record(Work::Inbound, at(32), at(70));
        history.record(Work::Health, at(80), at(120));
        assert_eq!(
            history.overlap(at(50), at(110)).map(|d| d.as_millis()),
            [20, 0, 30, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 10]
        );
    }
    #[test]
    fn health_phases_partition_the_wait_without_double_counting() {
        let mut history = History::default();
        let start = Instant::now();
        {
            let mut span = history.start(Work::Health);
            for work in [Work::Cleanup, Work::AntiEntropy, Work::Outbox, Work::Health] {
                span.switch(work);
            }
        }
        let end = Instant::now();
        assert_eq!(history.0.len(), 5);
        for (i, item) in history.0.iter().enumerate() {
            assert_eq!(item.0 as usize, [2, 10, 11, 12, 2][i]);
            if i > 0 {
                assert_eq!(history.0[i - 1].2, item.1);
            }
        }
        assert_eq!(
            history.overlap(start, end).into_iter().sum::<Duration>(),
            end - start
        );
    }

    #[test]
    fn evicted_work_stays_unattributed() {
        let mut history = History::default();
        let start = Instant::now();
        let at = |n| start + Duration::from_millis(n);
        for i in 0..150 {
            history.record(Work::Repair, at(i), at(i + 1));
        }
        assert_eq!(history.0.len(), WINDOW);
        assert_eq!(
            history.overlap(start, at(150)).map(|d| d.as_millis()),
            [0, 128, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 22]
        );
    }
}
