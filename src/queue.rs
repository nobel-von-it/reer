use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::{Error, Result};

/// Playback state of the player.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackState {
    Stopped,
    Playing,
    Paused,
}

impl PlaybackState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Playing => "playing",
            Self::Paused => "paused",
        }
    }
}

/// Result of removing a track from the queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoveOutcome {
    pub removed_path: PathBuf,
    pub was_current: bool,
}

/// In-memory playback queue and playback metadata.
#[derive(Debug, Clone)]
pub struct Queue {
    tracks: Vec<PathBuf>,
    current: Option<usize>,
    state: PlaybackState,
    volume: u8,
}

impl Default for Queue {
    fn default() -> Self {
        Self::new()
    }
}

impl Queue {
    pub const DEFAULT_VOLUME: u8 = 80;
    pub const MAX_VOLUME: u8 = 100;

    /// Creates an empty queue with default volume.
    pub fn new() -> Self {
        Self {
            tracks: Vec::new(),
            current: None,
            state: PlaybackState::Stopped,
            volume: Self::DEFAULT_VOLUME,
        }
    }

    pub fn tracks(&self) -> &[PathBuf] {
        &self.tracks
    }

    pub fn len(&self) -> usize {
        self.tracks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty()
    }

    pub fn current_index(&self) -> Option<usize> {
        self.current
    }

    pub fn current_track(&self) -> Option<&PathBuf> {
        self.current.and_then(|idx| self.tracks.get(idx))
    }

    pub fn state(&self) -> PlaybackState {
        self.state
    }

    pub fn set_state(&mut self, state: PlaybackState) {
        self.state = state;
    }

    pub fn volume(&self) -> u8 {
        self.volume
    }

    pub fn set_volume(&mut self, volume: u8) -> u8 {
        self.volume = volume.min(Self::MAX_VOLUME);
        self.volume
    }

    pub fn volume_up(&mut self, step: u8) -> u8 {
        self.volume = self.volume.saturating_add(step).min(Self::MAX_VOLUME);
        self.volume
    }

    pub fn volume_down(&mut self, step: u8) -> u8 {
        self.volume = self.volume.saturating_sub(step);
        self.volume
    }

    /// Appends a track to the end of the queue and returns its index.
    pub fn add(&mut self, path: PathBuf) -> usize {
        let idx = self.tracks.len();
        self.tracks.push(path);
        idx
    }

    /// Inserts a track at `index` (0-based), shifting subsequent tracks right.
    pub fn insert(&mut self, index: usize, path: PathBuf) -> Result<()> {
        if index > self.tracks.len() {
            return Err(Error::IndexOutOfBounds {
                index,
                len: self.tracks.len(),
            });
        }
        self.tracks.insert(index, path);
        if let Some(cur) = self.current
            && index <= cur
        {
            self.current = Some(cur + 1);
        }
        Ok(())
    }

    /// Removes the track at `index` (0-based).
    pub fn remove(&mut self, index: usize) -> Result<RemoveOutcome> {
        if index >= self.tracks.len() {
            return Err(Error::IndexOutOfBounds {
                index,
                len: self.tracks.len(),
            });
        }

        let removed_path = self.tracks.remove(index);
        let was_current = self.current == Some(index);

        self.current = match self.current {
            Some(cur) if index < cur => Some(cur - 1),
            Some(cur) if index == cur => {
                self.state = PlaybackState::Stopped;
                if self.tracks.is_empty() {
                    None
                } else if cur < self.tracks.len() {
                    Some(cur)
                } else {
                    Some(self.tracks.len() - 1)
                }
            }
            other => other,
        };

        Ok(RemoveOutcome {
            removed_path,
            was_current,
        })
    }

    /// Clears all tracks and resets playback state.
    pub fn clear(&mut self) {
        self.tracks.clear();
        self.current = None;
        self.state = PlaybackState::Stopped;
    }

    /// Selects a specific track index to play.
    pub fn select(&mut self, index: usize) -> Result<&PathBuf> {
        if index >= self.tracks.len() {
            return Err(Error::IndexOutOfBounds {
                index,
                len: self.tracks.len(),
            });
        }
        self.current = Some(index);
        Ok(&self.tracks[index])
    }

    /// Advances to the next track. Returns `Ok(None)` if the end of the queue is reached.
    pub fn advance_next(&mut self) -> Result<Option<usize>> {
        if self.tracks.is_empty() {
            return Err(Error::QueueEmpty);
        }
        let next = match self.current {
            None => Some(0),
            Some(cur) if cur + 1 < self.tracks.len() => Some(cur + 1),
            Some(_) => None,
        };
        self.current = next;
        if next.is_none() {
            self.state = PlaybackState::Stopped;
        }
        Ok(next)
    }

    /// Moves to the previous track (clamped to index 0).
    pub fn move_prev(&mut self) -> Result<usize> {
        if self.tracks.is_empty() {
            return Err(Error::QueueEmpty);
        }
        let prev = match self.current {
            None | Some(0) => 0,
            Some(cur) => cur - 1,
        };
        self.current = Some(prev);
        Ok(prev)
    }

    /// Shuffles the queue using a system-time-seeded PRNG while preserving `current`.
    pub fn shuffle(&mut self) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15);
        let pid = u64::from(std::process::id());
        let seed = nanos ^ pid.rotate_left(17) ^ 0xA076_1D64_78BD_642F;
        self.shuffle_with_seed(seed);
    }

    /// Deterministic Fisher-Yates shuffle, keeping `current` pointing to the same track.
    pub fn shuffle_with_seed(&mut self, mut state: u64) {
        if self.tracks.len() <= 1 {
            return;
        }
        if state == 0 {
            state = 0x9E37_79B9_7F4A_7C15;
        }

        for i in (1..self.tracks.len()).rev() {
            // xorshift64
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let j = (state as usize) % (i + 1);
            if i != j {
                self.tracks.swap(i, j);
                if let Some(cur) = self.current {
                    if cur == i {
                        self.current = Some(j);
                    } else if cur == j {
                        self.current = Some(i);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(name: &str) -> PathBuf {
        PathBuf::from(name)
    }

    #[test]
    fn add_and_insert_updates_current() {
        let mut q = Queue::new();
        assert_eq!(q.add(p("a.mp3")), 0);
        assert_eq!(q.add(p("c.mp3")), 1);
        q.select(1).unwrap();

        q.insert(1, p("b.mp3")).unwrap();
        assert_eq!(q.tracks(), &[p("a.mp3"), p("b.mp3"), p("c.mp3")]);
        assert_eq!(q.current_index(), Some(2));
        assert_eq!(q.current_track(), Some(&p("c.mp3")));
    }

    #[test]
    fn insert_out_of_bounds_fails() {
        let mut q = Queue::new();
        q.add(p("a.mp3"));
        let err = q.insert(2, p("b.mp3")).unwrap_err();
        assert!(matches!(err, Error::IndexOutOfBounds { index: 2, len: 1 }));
    }

    #[test]
    fn remove_before_and_at_current() {
        let mut q = Queue::new();
        q.add(p("0.mp3"));
        q.add(p("1.mp3"));
        q.add(p("2.mp3"));
        q.select(1).unwrap();
        q.set_state(PlaybackState::Playing);

        let res = q.remove(0).unwrap();
        assert!(!res.was_current);
        assert_eq!(q.current_index(), Some(0));
        assert_eq!(q.current_track(), Some(&p("1.mp3")));
        assert_eq!(q.state(), PlaybackState::Playing);

        let res = q.remove(0).unwrap();
        assert!(res.was_current);
        assert_eq!(q.state(), PlaybackState::Stopped);
        assert_eq!(q.current_index(), Some(0));
        assert_eq!(q.current_track(), Some(&p("2.mp3")));

        let res = q.remove(0).unwrap();
        assert!(res.was_current);
        assert!(q.is_empty());
        assert_eq!(q.current_index(), None);
    }

    #[test]
    fn next_and_prev_navigation() {
        let mut q = Queue::new();
        assert!(matches!(q.advance_next(), Err(Error::QueueEmpty)));
        assert!(matches!(q.move_prev(), Err(Error::QueueEmpty)));

        q.add(p("a.mp3"));
        q.add(p("b.mp3"));

        assert_eq!(q.advance_next().unwrap(), Some(0));
        assert_eq!(q.advance_next().unwrap(), Some(1));
        assert_eq!(q.advance_next().unwrap(), None);
        assert_eq!(q.state(), PlaybackState::Stopped);

        assert_eq!(q.move_prev().unwrap(), 0);
        q.select(1).unwrap();
        assert_eq!(q.move_prev().unwrap(), 0);
        assert_eq!(q.move_prev().unwrap(), 0);
    }

    #[test]
    fn volume_clamping() {
        let mut q = Queue::new();
        assert_eq!(q.volume(), Queue::DEFAULT_VOLUME);
        assert_eq!(q.volume_up(50), 100);
        assert_eq!(q.volume_down(150), 0);
        assert_eq!(q.set_volume(120), 100);
    }

    #[test]
    fn shuffle_preserves_current_track() {
        let mut q = Queue::new();
        for i in 0..8 {
            q.add(p(&format!("{i}.mp3")));
        }
        q.select(3).unwrap();
        let active = q.current_track().cloned();

        q.shuffle_with_seed(42);
        assert_eq!(q.len(), 8);
        assert_eq!(q.current_track().cloned(), active);
    }

    #[test]
    fn clear_resets_everything() {
        let mut q = Queue::new();
        q.add(p("a.mp3"));
        q.select(0).unwrap();
        q.set_state(PlaybackState::Playing);

        q.clear();
        assert!(q.is_empty());
        assert_eq!(q.current_index(), None);
        assert_eq!(q.state(), PlaybackState::Stopped);
    }
}
