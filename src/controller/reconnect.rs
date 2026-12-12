//! Automatic reconnecting: a speaker or Apple TV that drops out on its own
//! (asleep, off the network, its connection lost) is tried again, with
//! growing waits, while the user hasn't picked something else.

use super::*;
use std::time::{Duration, Instant};

/// Waits before each attempt; one attempt per entry.
const BACKOFF: [u64; 6] = [5, 10, 20, 40, 60, 60];
/// Gives up on a device that hasn't come back in this long.
const GIVE_UP_AFTER: Duration = Duration::from_secs(10 * 60);

/// A destination being reconnected.
pub(super) struct Dropped {
    pub attempts: usize,
    pub next: Instant,
    pub since: Instant,
}

/// Why a Chromecast session ended, in words that mean someone chose to stop
/// it (another phone cast to it, or it was stopped on the device), so it
/// mustn't be reconnected.
pub(super) fn ended_on_purpose(reason: &str) -> bool {
    reason.contains("another device started casting") || reason.contains("stopped on the device")
}

/// What to do when a Chromecast session ends with `reason`.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum CastEnd {
    /// It was playing and dropped out (or a reconnect attempt failed):
    /// keep trying.
    Reconnect,
    /// Someone else took it over or stopped it on the device.
    LeaveStopped,
    /// It never started (e.g. couldn't fetch the stream): say why, don't
    /// retry behind the user's back.
    Failed,
}

/// `was_playing`: it had started playing; `retrying`: this was a reconnect
/// attempt.
pub(super) fn cast_end(reason: &str, was_playing: bool, retrying: bool) -> CastEnd {
    if ended_on_purpose(reason) {
        CastEnd::LeaveStopped
    } else if was_playing || retrying {
        CastEnd::Reconnect
    } else {
        CastEnd::Failed
    }
}

/// The wait before attempt number `attempts` (counting from 0), or None
/// once the attempts are used up.
pub(super) fn backoff(attempts: usize) -> Option<Duration> {
    BACKOFF.get(attempts).map(|s| Duration::from_secs(*s))
}

impl Controller {
    /// `keys` dropped out by themselves: reconnect them.
    pub(super) fn note_dropped(&mut self, keys: &[String]) {
        let now = Instant::now();
        for k in keys {
            let e = self.dropped.entry(k.clone()).or_insert(Dropped { attempts: 0, next: now, since: now });
            match backoff(e.attempts) {
                Some(wait) => e.next = now + wait,
                None => e.next = now + GIVE_UP_AFTER, // (given up below)
            }
            log::info!("{k} dropped out; reconnecting (attempt {} soon)", e.attempts + 1);
        }
        self.update_reconnect_view();
    }

    /// The user (or mirroring) decided what plays: stop reconnecting `key`,
    /// or everything with None.
    pub(super) fn forget_dropped(&mut self, key: Option<&str>) {
        match key {
            Some(k) => {
                self.dropped.remove(k);
            }
            None => self.dropped.clear(),
        }
        self.update_reconnect_view();
    }

    fn update_reconnect_view(&mut self) {
        self.view.reconnecting = self.dropped.keys().cloned().collect();
    }

    /// Whether a destination is on the network now.
    fn present(&self, key: &str) -> bool {
        match key.strip_prefix("cast:") {
            Some(id) => self.view.casts.iter().any(|c| c.id == id),
            None => self.view.devices.iter().any(|d| d.node == key),
        }
    }

    /// Tries again the dropped destinations that are due and on the network.
    pub(super) async fn reconnect_due(&mut self) {
        let now = Instant::now();
        // Gone for good, or out of attempts.
        let expired: Vec<String> = self
            .dropped
            .iter()
            .filter(|(_, d)| d.since.elapsed() > GIVE_UP_AFTER || d.attempts >= BACKOFF.len())
            .map(|(k, _)| k.clone())
            .collect();
        for k in expired {
            log::warn!("giving up reconnecting {k}");
            self.dropped.remove(&k);
            let name = self.destination_name(&k);
            self.view.audio_error = Some(format!("Lost {name}, and couldn't reconnect. Click it to try again."));
        }
        let due: Vec<String> = self.dropped.iter().filter(|(k, d)| d.next <= now && self.present(k)).map(|(k, _)| k.clone()).collect();
        for k in due {
            if self.view.targets.contains(&k) {
                continue;
            }
            if let Some(d) = self.dropped.get_mut(&k) {
                d.attempts += 1;
                d.next = now + backoff(d.attempts).unwrap_or(GIVE_UP_AFTER);
            }
            log::info!("reconnecting {k}");
            let mut t = self.view.targets.clone();
            t.push(k.clone());
            self.set_targets(t).await;
            // AirPlay: back once routed. Chromecasts: once playing again
            // (CastEvent::Playing).
            if !k.starts_with("cast:") && self.view.targets.contains(&k) && !self.view.failed.contains(&k) {
                log::info!("reconnected {k}");
                self.dropped.remove(&k);
                self.view.audio_error = None;
            }
        }
        self.update_reconnect_view();
    }

    /// A destination's display name.
    pub(super) fn destination_name(&self, key: &str) -> String {
        self.view.destinations().into_iter().find(|d| d.2 == key).map(|d| d.0).unwrap_or_else(|| key.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_policy() {
        // Stopped by someone: leave it alone. Lost: reconnect.
        assert!(ended_on_purpose("another device started casting"));
        assert!(ended_on_purpose("casting was stopped on the device"));
        assert!(!ended_on_purpose("connection to Kitchen lost"));
        assert!(!ended_on_purpose("playback ended (ERROR)"));
        // Only something that was playing (or is being reconnected) is
        // retried; a speaker that never started reports why instead.
        assert_eq!(cast_end("connection to Kitchen lost", true, false), CastEnd::Reconnect);
        assert_eq!(cast_end("device rejected the stream (LOAD_FAILED)", false, false), CastEnd::Failed);
        assert_eq!(cast_end("device rejected the stream (LOAD_FAILED)", false, true), CastEnd::Reconnect);
        assert_eq!(cast_end("another device started casting", true, false), CastEnd::LeaveStopped);
        // Growing waits, then no more attempts.
        assert_eq!(backoff(0), Some(Duration::from_secs(5)));
        assert!(backoff(1) > backoff(0));
        assert_eq!(backoff(BACKOFF.len()), None);
        let total: u64 = BACKOFF.iter().sum();
        assert!(total <= GIVE_UP_AFTER.as_secs());
    }
}
