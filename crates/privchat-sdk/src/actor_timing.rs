//! Optional local diagnostics for foreground RPC queueing. Do not retain
//! command data or identifiers. Each actor owns its own recent work intervals.
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

#[derive(Clone, Copy)]
pub(super) enum Work {
    Inbound,
    Repair,
    Health,
    Sync,
    Reconnect,
    Command,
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

    fn overlap(&self, queued: Instant, now: Instant) -> [Duration; 7] {
        let mut totals = [Duration::ZERO; 7];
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
        totals[6] = remaining;
        totals
    }

    pub(super) fn report(&self, queued: Instant, head: bool) {
        let now = Instant::now();
        if now.saturating_duration_since(queued) < Duration::from_millis(100) {
            return;
        }
        let [inbound, repair, health, sync, reconnect, command, other] =
            self.overlap(queued, now).map(|d| d.as_micros());
        eprintln!(
            "timeline_wait {} {inbound} {repair} {health} {sync} {reconnect} {command} {other}",
            if head { "head" } else { "submit" }
        );
    }
}

pub(super) struct Interval<'a> {
    history: &'a mut History,
    work: Work,
    start: Instant,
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
    fn only_charge_work_overlapping_the_wait() {
        let mut history = History::default();
        let start = Instant::now();
        let at = |n| start + Duration::from_millis(n);
        history.record(Work::Sync, start, at(30));
        history.record(Work::Inbound, at(32), at(70));
        history.record(Work::Health, at(80), at(120));
        assert_eq!(
            history.overlap(at(50), at(110)).map(|d| d.as_millis()),
            [20, 0, 30, 0, 0, 0, 10]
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
            [0, 128, 0, 0, 0, 0, 22]
        );
    }
}
