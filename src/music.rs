//! Music queue state.
//!
//! Progressive streaming was rejected as too invasive for the current wire
//! protocol: peer audio is 20 ms ADPCM over UDP (`Packet::Audio`), and
//! `MediaLibrary::load_sound_pcm` already decodes a whole file to 48 kHz mono
//! (the soundboard does the same). Music therefore reuses that decode plus the
//! soundboard network pacer, and this module only owns *which track plays
//! next* so the app layer can auto-advance on track end / skipped tracks /
//! freshly downloaded sounds.

use std::collections::VecDeque;
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MusicTrack {
    pub name: String,
    pub path: PathBuf,
}

impl MusicTrack {
    pub fn new(name: impl Into<String>, path: PathBuf) -> Self {
        Self {
            name: name.into(),
            path,
        }
    }

    /// Short label shown in the UI ("name.ext").
    pub fn label(&self) -> String {
        let ext = self
            .path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ext.is_empty() {
            self.name.clone()
        } else {
            format!("{}.{}", self.name, ext)
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct MusicQueue {
    current: Option<MusicTrack>,
    queued: VecDeque<MusicTrack>,
}

impl MusicQueue {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn current(&self) -> Option<&MusicTrack> {
        self.current.as_ref()
    }

    pub fn queued(&self) -> Vec<&MusicTrack> {
        self.queued.iter().collect()
    }

    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.queued.len()
    }

    pub fn is_empty(&self) -> bool {
        self.current.is_none() && self.queued.is_empty()
    }

    /// Append a track to "up next". Returns its 0-based queue index.
    pub fn enqueue(&mut self, track: MusicTrack) -> usize {
        let idx = self.queued.len();
        self.queued.push_back(track);
        idx
    }

    /// Make `track` the playing track (replaces any current one).
    pub fn play_now(&mut self, track: MusicTrack) {
        self.current = Some(track);
    }

    /// Drop the current track and promote the next queued one, if any.
    /// Returns the new current track.
    pub fn advance(&mut self) -> Option<&MusicTrack> {
        self.current = self.queued.pop_front();
        self.current.as_ref()
    }

    /// Clear current + queue (used by "stop music").
    pub fn stop(&mut self) {
        self.current = None;
        self.queued.clear();
    }

    /// Remove the queued track at `index`; the playing track is unaffected.
    pub fn remove(&mut self, index: usize) -> Option<MusicTrack> {
        self.queued.remove(index)
    }

    pub fn clear_queue(&mut self) {
        self.queued.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(name: &str) -> MusicTrack {
        MusicTrack::new(name, PathBuf::from(format!("{name}.mp3")))
    }

    #[test]
    fn enqueue_remove_and_advance_in_order() {
        let mut q = MusicQueue::new();
        assert!(q.is_empty());
        q.play_now(track("a"));
        assert_eq!(q.enqueue(track("b")), 0);
        assert_eq!(q.enqueue(track("c")), 1);
        assert_eq!(q.enqueue(track("d")), 2);
        let removed = q.remove(1).unwrap();
        assert_eq!(removed.name, "c");
        assert_eq!(q.len(), 2);
        assert_eq!(q.advance().unwrap().name, "b");
        assert_eq!(q.advance().unwrap().name, "d");
        assert!(q.advance().is_none());
        assert!(q.current().is_none());
    }

    #[test]
    fn remove_out_of_range_is_none_and_stop_clears_all() {
        let mut q = MusicQueue::new();
        q.play_now(track("a"));
        q.enqueue(track("b"));
        assert!(q.remove(9).is_none());
        q.stop();
        assert!(q.is_empty());
        assert_eq!(q.len(), 0);
    }
}
