//! A driver's millisecond stamps on the host clock.
//!
//! WinMM stamps a message with whole milliseconds since the port was started, on a clock of its
//! own, and calls back a little later. The call's own time is the finer of the two while the
//! system keeps up; when the callback is held back, only the stamp still knows when the key was
//! struck. So a message is placed when its callback came, but no later than its stamp allows.

/// One count of the stamps.
const TICK_NS: i64 = 1_000_000;
/// How far the two clocks may drift apart: the most the estimate moves by itself. Crystals differ
/// by a tenth of this.
const DRIFT_PPM: i64 = 200;
/// A callback later than this is not believed: the stamps are not what they should be.
const MAX_LATE_NS: i64 = 50_000_000;

struct Seen {
    /// The stamp, without its wrapping every 49 days.
    stamp_ms: i64,
    now_ns: i64,
    /// Host time of stamp 0 plus the shortest time a callback took.
    offset_ns: i64,
}

#[derive(Default)]
pub(crate) struct Stamps(Option<Seen>);

impl Stamps {
    /// The host time of a message stamped `stamp_ms` whose callback runs at `now_ns`.
    pub fn place(&mut self, stamp_ms: u32, now_ns: u64) -> u64 {
        let now_ns = now_ns as i64;
        let Some(seen) = &mut self.0 else {
            let stamp_ms = i64::from(stamp_ms);
            self.0 = Some(Seen {
                stamp_ms,
                now_ns,
                offset_ns: now_ns - stamp_ms * TICK_NS,
            });
            return now_ns as u64;
        };
        // Stamps may step back a little between a SysEx and a note.
        seen.stamp_ms += i64::from(stamp_ms.wrapping_sub(seen.stamp_ms as u32) as i32);
        let measured = now_ns - seen.stamp_ms * TICK_NS;
        let drift = (now_ns - seen.now_ns) / 1_000_000 * DRIFT_PPM;
        seen.offset_ns = (seen.offset_ns + drift).min(measured);
        seen.now_ns = now_ns;
        let late = measured - seen.offset_ns - TICK_NS;
        if late > MAX_LATE_NS {
            seen.offset_ns = measured;
            return now_ns as u64;
        }
        (now_ns - late.max(0)) as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;
    const START: u64 = 5_000 * MS;

    /// Messages at `at` ns after the start, their callbacks `delay` ns later, on a driver clock
    /// that runs `ppm` fast; how far from the truth each was placed.
    fn errors(messages: impl Iterator<Item = (u64, u64)>, ppm: i64) -> Vec<i64> {
        let mut stamps = Stamps::default();
        messages
            .map(|(at, delay)| {
                let driver = at as i64 + at as i64 / 1_000_000 * ppm;
                let placed = stamps.place((driver / TICK_NS) as u32, START + at + delay);
                placed as i64 - (START + at) as i64
            })
            .collect()
    }

    #[test]
    fn a_prompt_callback_is_its_own_time() {
        // 7.3 ms apart, so the stamps round differently each time.
        let worst = errors((0..1000).map(|i| (i * 7_300_000, 50_000)), 0)
            .into_iter()
            .map(|e| (e - 50_000).abs())
            .max();
        assert_eq!(worst, Some(0));
    }

    #[test]
    fn a_late_callback_is_put_back_to_its_stamp() {
        let late = |i: u64| if i % 10 == 9 { 20 * MS } else { 50_000 };
        let worst = errors((0..1000).map(|i| (i * 7_300_000, late(i))), 0)
            .into_iter()
            .map(i64::abs)
            .max()
            .unwrap();
        assert!(worst <= 1_100_000, "{worst} ns off");
    }

    #[test]
    fn drifting_clocks_stay_together_for_hours() {
        for ppm in [-50, 50] {
            // A note every 0.73 s for four hours, then one after an hour's rest.
            let notes = (0..20_000).map(|i| (i * 730_100_000, 50_000));
            let rest = std::iter::once((20_000 * 730_100_000 + 3_600_000 * MS, 50_000));
            let worst = errors(notes.chain(rest), ppm)
                .into_iter()
                .map(i64::abs)
                .max()
                .unwrap();
            assert!(worst <= 60_000, "{ppm} ppm: {worst} ns off");
        }
    }

    #[test]
    fn the_stamps_may_wrap_and_step_back() {
        let mut stamps = Stamps::default();
        assert_eq!(stamps.place(u32::MAX - 1, START), START);
        assert_eq!(stamps.place(8, START + 10 * MS), START + 10 * MS);
        assert_eq!(stamps.place(7, START + 10 * MS), START + 10 * MS);
        assert_eq!(stamps.place(20, START + 22 * MS), START + 22 * MS);
    }

    #[test]
    fn stamps_that_stand_still_are_not_believed() {
        let mut stamps = Stamps::default();
        stamps.place(0, START);
        assert_eq!(stamps.place(0, START + 1000 * MS), START + 1000 * MS);
        assert_eq!(stamps.place(0, START + 2000 * MS), START + 2000 * MS);
    }
}
