//! Portable attempt state. Monotonic clock readings are process-local, so save
//! elapsed durations and re-anchor the clocks when the checkpoint is opened.
use super::*;
use crate::platform::{DateTime, Duration};
use serde_derive::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
struct SavedSplit {
    real_ns: Option<i64>,
    game_ns: Option<i64>,
}

#[derive(Serialize, Deserialize)]
struct Checkpoint {
    version: u32,
    run_xml: String,
    timing_method: TimingMethod,
    comparison: String,
    started_ns: i64,
    duration_ns: i64,
    paused_ns: i64,
    real_ns: i64,
    game_ns: Option<i64>,
    game_paused: bool,
    completed: Vec<SavedSplit>,
    split_pause_ns: Vec<i64>,
    game_time_was_set: bool,
}

fn ns(t: TimeSpan) -> Result<i64, &'static str> {
    t.to_duration()
        .whole_nanoseconds()
        .try_into()
        .map_err(|_| "Clock out of range")
}
fn span(n: i64) -> TimeSpan {
    Duration::nanoseconds(n).into()
}

impl Timer {
    /// Serializes a paused attempt, its route, settings, clocks and skipped splits.
    /// Autosplitter memory and transient custom counters are not included.
    pub fn save_checkpoint(&self) -> Result<String, &'static str> {
        if self.current_phase() != Paused {
            return Err("Pause the timer first");
        }
        let a = self.active_attempt.as_ref().unwrap();
        let t = a.current_time(&self.run);
        let mut run_xml = String::new();
        crate::run::saver::livesplit::save_run(&self.run, &mut run_xml)
            .map_err(|_| "Could not save splits")?;
        let mut completed = Vec::new();
        for s in &self.run.segments()[..self.current_split_index().unwrap()] {
            completed.push(SavedSplit {
                real_ns: s.split_time().real_time.map(ns).transpose()?,
                game_ns: s.split_time().game_time.map(ns).transpose()?,
            });
        }
        let cp = Checkpoint {
            version: 2,
            run_xml,
            timing_method: self.current_timing_method,
            comparison: self.current_comparison.clone(),
            started_ns: a
                .attempt_started
                .time
                .unix_timestamp_nanos()
                .try_into()
                .map_err(|_| "Start date out of range")?,
            duration_ns: ns(self.current_attempt_duration())?,
            paused_ns: ns(self.get_pause_time().unwrap_or_default())?,
            real_ns: ns(t.real_time)?,
            game_ns: t.game_time.map(ns).transpose()?,
            game_paused: a.game_time_paused_at.is_some(),
            split_pause_ns: (0..completed.len())
                .map(|i| ns(a.split_pause_times.get(i).copied().unwrap_or_default()))
                .collect::<Result<Vec<_>, _>>()?,
            game_time_was_set: a.game_time_was_set,
            completed,
        };
        serde_json::to_string(&cp).map_err(|_| "Could not encode checkpoint")
    }

    /// Restores a checkpoint into an idle timer, including the saved route. All validation
    /// precedes replacing the timer. The attempt stays paused until explicitly resumed.
    pub fn restore_checkpoint(&mut self, bytes: &[u8]) -> Result<(), &'static str> {
        if self.current_phase() != NotRunning {
            return Err("A timer attempt is already active");
        }
        let c: Checkpoint = serde_json::from_slice(bytes).map_err(|_| "Invalid checkpoint")?;
        if c.version != 2 {
            return Err("Unsupported checkpoint version");
        }
        let run =
            crate::run::parser::livesplit::parse(&c.run_xml).map_err(|_| "Invalid saved splits")?;
        let index = c.completed.len();
        if index >= run.len()
            || c.duration_ns < 0
            || c.paused_ns < 0
            || c.split_pause_ns.len() != index
            || c.split_pause_ns.iter().any(|n| *n < 0 || *n > c.paused_ns)
            || (c.game_paused && c.game_ns.is_none())
        {
            return Err("Invalid checkpoint state");
        }
        let started = DateTime::from_unix_timestamp_nanos(c.started_ns.into())
            .map_err(|_| "Invalid start date")?;
        let mut timer = Timer::new(run).map_err(|_| "Empty splits")?;
        for (s, saved) in timer.run.segments_mut().iter_mut().zip(c.completed) {
            s.set_split_time(Time {
                real_time: saved.real_ns.map(span),
                game_time: saved.game_ns.map(span),
            });
        }
        let real = span(c.real_ns);
        let game = c.game_ns.map(span);
        // Time spent with the app closed is part of the pause in the attempt history.
        let started = AtomicDateTime::new(started, false);
        let saved_duration = span(c.duration_ns);
        let duration = saved_duration.max(AtomicDateTime::now() - started);
        let offline = duration - saved_duration;
        timer.active_attempt = Some(ActiveAttempt {
            state: State::NotEnded {
                current_split_index: index,
                time_paused_at: Some(real),
            },
            attempt_started: started,
            start_time: TimeStamp::now(),
            prior_duration: duration,
            split_pause_times: c.split_pause_ns.into_iter().map(span).collect(),
            game_time_was_set: c.game_time_was_set,
            original_offset: real + span(c.paused_ns) + offline,
            adjusted_offset: real,
            loading_times: game.map(|t| real - t),
            game_time_paused_at: game.filter(|_| c.game_paused),
        });
        timer.current_timing_method = c.timing_method;
        timer
            .set_current_comparison(c.comparison)
            .map_err(|_| "Invalid saved comparison")?;
        timer.run.mark_as_modified();
        *self = timer;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn timer() -> Timer {
        let mut run = Run::new();
        run.set_game_name("Saved Game");
        run.set_category_name("Any%");
        for name in ["First", "Skipped", "Current", "Last"] {
            run.push_segment(Segment::new(name));
        }
        Timer::new(run).unwrap()
    }

    fn checkpoint() -> (Timer, String) {
        let mut timer = timer();
        timer.start().unwrap();
        timer.set_game_time(TimeSpan::from_seconds(31.25)).unwrap();
        timer.pause_game_time().unwrap();
        timer.split().unwrap();
        timer.skip_split().unwrap();
        timer.pause().unwrap();
        let saved = timer.save_checkpoint().unwrap();
        (timer, saved)
    }

    #[test]
    fn round_trip_loads_route_both_clocks_skips_and_same_attempt_paused() {
        let (first, bytes) = checkpoint();
        let mut other_run = Run::new();
        other_run.push_segment(Segment::new("Different route"));
        let mut second = Timer::new(other_run).unwrap();
        second.restore_checkpoint(bytes.as_bytes()).unwrap();
        assert_eq!(second.current_phase(), Paused);
        assert_eq!(second.current_split_index(), Some(2));
        assert_eq!(
            second.snapshot().current_time(),
            first.snapshot().current_time()
        );
        assert_eq!(second.run().game_name(), "Saved Game");
        assert_eq!(second.run().segments()[1].name(), "Skipped");
        assert_eq!(second.run().segments()[1].split_time(), Time::default());
        assert_eq!(second.run().attempt_count(), first.run().attempt_count());
        assert_eq!(
            second.active_attempt.as_ref().unwrap().attempt_started.time,
            first.active_attempt.as_ref().unwrap().attempt_started.time
        );
        assert!(second.is_game_time_paused());
        second.resume().unwrap();
        assert_eq!(
            second.snapshot().current_time().game_time,
            first.snapshot().current_time().game_time
        );
        second.resume_game_time().unwrap();
        second.split().unwrap();
        second.split().unwrap();
        assert_eq!(second.current_phase(), Ended);
    }

    #[test]
    fn invalid_or_active_restore_never_replaces_timer() {
        let (_, bytes) = checkpoint();
        let mut target = timer();
        for invalid in [b"broken".as_slice(), br#"{"version":999}"#.as_slice()] {
            assert!(target.restore_checkpoint(invalid).is_err());
            assert_eq!(target.current_phase(), NotRunning);
            assert_eq!(target.run().game_name(), "Saved Game");
        }
        target.restore_checkpoint(bytes.as_bytes()).unwrap();
        let before = target.snapshot().current_time();
        assert!(target.restore_checkpoint(bytes.as_bytes()).is_err());
        assert_eq!(target.snapshot().current_time(), before);
    }

    #[test]
    fn invalid_comparison_and_progress_are_rejected_without_replacing_route() {
        let (_, bytes) = checkpoint();
        for (key, value) in [
            ("comparison", serde_json::json!("Not a comparison")),
            ("version", serde_json::json!(999)),
            ("paused_ns", serde_json::json!(-1)),
            ("split_pause_ns", serde_json::json!([])),
            ("game_ns", serde_json::Value::Null),
        ] {
            let mut saved: serde_json::Value = serde_json::from_str(&bytes).unwrap();
            saved[key] = value;
            let mut target = timer();
            assert!(
                target
                    .restore_checkpoint(&serde_json::to_vec(&saved).unwrap())
                    .is_err(),
                "{key}"
            );
            assert_eq!(target.current_phase(), NotRunning);
        }
    }

    #[test]
    fn uninitialized_game_time_and_negative_start_offset_survive() {
        let mut first = timer();
        first.run.set_offset(TimeSpan::from_seconds(-10.0));
        first.start().unwrap();
        first.pause().unwrap();
        let before = first.snapshot().current_time();
        assert!(before.real_time.unwrap() < TimeSpan::zero());
        assert!(before.game_time.is_none());
        let mut restored = timer();
        restored
            .restore_checkpoint(first.save_checkpoint().unwrap().as_bytes())
            .unwrap();
        assert_eq!(restored.snapshot().current_time(), before);
        assert_eq!(restored.run().offset(), first.run().offset());
    }

    #[test]
    fn pause_history_and_explicit_game_time_flag_survive() {
        let (first, bytes) = checkpoint();
        let mut restored = timer();
        restored.restore_checkpoint(bytes.as_bytes()).unwrap();
        let old = first.active_attempt.as_ref().unwrap();
        let new = restored.active_attempt.as_ref().unwrap();
        assert_eq!(new.game_time_was_set, old.game_time_was_set);
        assert_eq!(new.split_pause_times.len(), 2);
        assert_eq!(new.split_pause_times[0], old.split_pause_times[0]);
        assert!(new.prior_duration >= old.prior_duration);
    }

    #[test]
    fn transient_counter_values_are_not_saved() {
        let (mut first, _) = checkpoint();
        first.run.metadata_mut().custom_variable_mut("hits").value = "1234567".into();
        first
            .run
            .segment_mut(0)
            .variables_mut()
            .insert("hits".into(), "7654321".into());
        let saved = first.save_checkpoint().unwrap();
        assert!(!saved.contains("1234567"));
        assert!(!saved.contains("7654321"));
    }

    #[cfg(feature = "auto-splitting")]
    #[test]
    fn checkpoint_keeps_selected_autosplitter_events_and_order() {
        use crate::auto_splitting::settings;
        let (mut first, _) = checkpoint();
        let mut events = settings::List::new();
        events.push(settings::Value::String("Dash".into()));
        events.push(settings::Value::String("Bell Beast".into()));
        let mut map = settings::Map::new();
        map.insert("splits".into(), settings::Value::List(events));
        let mut config = crate::StoredAutoSplitterSettings::new();
        config.set_script_path(Some("/tmp/selected.wasm"));
        config.set_settings_map(map);
        first.set_stored_auto_splitter_settings(&config);
        let mut restored = timer();
        restored
            .restore_checkpoint(first.save_checkpoint().unwrap().as_bytes())
            .unwrap();
        assert_eq!(
            restored.run().stored_auto_splitter_settings().unwrap(),
            config
        );
    }
}
