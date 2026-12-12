//! Deterministic shuffle history session and queue state reducer.

use opentunes_model::{AppError, AppResult, RepeatMode, TrackMetadata};
use std::collections::{BTreeSet, VecDeque};

#[derive(Debug, Clone)]
struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self {
            state: if seed == 0 { 0x9E37_79B9_7F4A_7C15 } else { seed },
        }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn shuffle_slice<T>(&mut self, slice: &mut [T]) {
        for i in (1..slice.len()).rev() {
            let j = (self.next_u64() as usize) % (i + 1);
            slice.swap(i, j);
        }
    }
}

fn remap_move_index(idx: usize, from: usize, to: usize) -> usize {
    if idx == from {
        to
    } else if from < to && idx > from && idx <= to {
        idx - 1
    } else if to < from && idx >= to && idx < from {
        idx + 1
    } else {
        idx
    }
}

/// Deterministic shuffle session avoiding immediate repeats and preserving exact forward/backward history.
#[derive(Debug, Clone)]
pub struct ShuffleSession {
    rng: SplitMix64,
    queue_len: usize,
    current_index: Option<usize>,
    history: Vec<usize>,
    history_pos: usize,
    remaining: VecDeque<usize>,
    next_cycle: VecDeque<usize>,
}

impl Default for ShuffleSession {
    fn default() -> Self {
        Self::new()
    }
}

impl ShuffleSession {
    pub fn new() -> Self {
        Self::with_seed(0x9E37_79B9_7F4A_7C15)
    }

    pub fn with_seed(seed: u64) -> Self {
        Self {
            rng: SplitMix64::new(seed),
            queue_len: 0,
            current_index: None,
            history: Vec::new(),
            history_pos: 0,
            remaining: VecDeque::new(),
            next_cycle: VecDeque::new(),
        }
    }

    fn build_cycle(&mut self, avoid_first: Option<usize>, exclude: Option<usize>) -> VecDeque<usize> {
        let mut items: Vec<usize> = (0..self.queue_len)
            .filter(|&i| Some(i) != exclude)
            .collect();
        self.rng.shuffle_slice(&mut items);
        if items.len() > 1 {
            if let Some(avoid) = avoid_first {
                if items[0] == avoid {
                    let swap_idx = 1 + (self.rng.next_u64() as usize) % (items.len() - 1);
                    items.swap(0, swap_idx);
                }
            }
        }
        items.into()
    }

    fn ensure_next_cycle(&mut self) {
        if self.next_cycle.is_empty() && self.queue_len > 0 {
            self.next_cycle = self.build_cycle(self.current_index, None);
        }
    }

    pub fn reset(&mut self, queue_len: usize, start_index: Option<usize>) {
        self.queue_len = queue_len;
        self.history.clear();
        self.history_pos = 0;
        self.remaining.clear();
        self.next_cycle.clear();

        if queue_len == 0 {
            self.current_index = None;
            return;
        }

        if let Some(start) = start_index.filter(|&idx| idx < queue_len) {
            self.current_index = Some(start);
            self.history.push(start);
            self.remaining = self.build_cycle(Some(start), Some(start));
        } else {
            self.current_index = None;
            self.remaining = self.build_cycle(None, None);
        }
        self.ensure_next_cycle();
    }

    pub fn current_index(&self) -> Option<usize> {
        self.current_index
    }

    pub fn peek_next_index(&self, repeat_mode: RepeatMode) -> Option<usize> {
        if self.queue_len == 0 {
            return None;
        }
        if repeat_mode == RepeatMode::One {
            return self.current_index;
        }
        if !self.history.is_empty() && self.history_pos + 1 < self.history.len() {
            return Some(self.history[self.history_pos + 1]);
        }
        if let Some(&idx) = self.remaining.front() {
            return Some(idx);
        }
        if repeat_mode == RepeatMode::All {
            return self.next_cycle.front().copied();
        }
        None
    }

    pub fn next(&mut self, repeat_mode: RepeatMode) -> Option<usize> {
        if self.queue_len == 0 {
            return None;
        }
        if repeat_mode == RepeatMode::One {
            return self.current_index;
        }
        if !self.history.is_empty() && self.history_pos + 1 < self.history.len() {
            self.history_pos += 1;
            self.current_index = Some(self.history[self.history_pos]);
            return self.current_index;
        }

        if self.remaining.is_empty() {
            if repeat_mode != RepeatMode::All {
                return None;
            }
            self.ensure_next_cycle();
            self.remaining = std::mem::take(&mut self.next_cycle);
            if self.queue_len > 1 && self.remaining.front().copied() == self.current_index {
                let mut vec: Vec<usize> = self.remaining.drain(..).collect();
                if vec.len() > 1 {
                    vec.swap(0, 1);
                }
                self.remaining = vec.into();
            }
        }

        let next_idx = self.remaining.pop_front()?;
        self.history.push(next_idx);
        self.history_pos = self.history.len() - 1;
        self.current_index = Some(next_idx);

        if self.remaining.is_empty() {
            self.next_cycle = self.build_cycle(self.current_index, None);
        }
        Some(next_idx)
    }

    pub fn previous(&mut self) -> Option<usize> {
        if self.history.is_empty() || self.history_pos == 0 {
            return None;
        }
        self.history_pos -= 1;
        self.current_index = Some(self.history[self.history_pos]);
        self.current_index
    }

    pub fn jump_to(&mut self, index: usize) {
        if index >= self.queue_len {
            return;
        }
        if self.current_index == Some(index) {
            return;
        }

        if !self.history.is_empty() {
            self.history.truncate(self.history_pos + 1);
        }
        self.history.push(index);
        self.history_pos = self.history.len() - 1;
        self.current_index = Some(index);

        self.remaining.retain(|&i| i != index);
        if self.remaining.is_empty() {
            self.next_cycle = self.build_cycle(self.current_index, None);
        } else if self.next_cycle.front().copied() == Some(index) && self.next_cycle.len() > 1 {
            let mut vec: Vec<usize> = self.next_cycle.drain(..).collect();
            vec.swap(0, 1);
            self.next_cycle = vec.into();
        }
    }

    pub fn on_insert_play_next(&mut self, inserted_index: usize) {
        let clamped = inserted_index.min(self.queue_len);
        self.queue_len += 1;

        if let Some(cur) = self.current_index {
            if cur >= clamped {
                self.current_index = Some(cur + 1);
            }
        }
        for idx in &mut self.history {
            if *idx >= clamped {
                *idx += 1;
            }
        }
        for idx in &mut self.remaining {
            if *idx >= clamped {
                *idx += 1;
            }
        }
        for idx in &mut self.next_cycle {
            if *idx >= clamped {
                *idx += 1;
            }
        }

        if !self.history.is_empty() && self.history_pos + 1 < self.history.len() {
            self.history.insert(self.history_pos + 1, clamped);
        } else {
            self.remaining.push_front(clamped);
        }
        if !self.next_cycle.is_empty() {
            self.next_cycle.push_back(clamped);
        }
    }

    pub fn on_add_to_queue_end(&mut self, appended_index: usize) {
        let new_idx = appended_index.min(self.queue_len);
        self.queue_len += 1;
        self.remaining.push_back(new_idx);
        if !self.next_cycle.is_empty() {
            self.next_cycle.push_back(new_idx);
        }
    }

    pub fn on_move_item(&mut self, from: usize, to: usize) {
        if from >= self.queue_len || to >= self.queue_len || from == to {
            return;
        }
        if let Some(cur) = self.current_index {
            self.current_index = Some(remap_move_index(cur, from, to));
        }
        for idx in &mut self.history {
            *idx = remap_move_index(*idx, from, to);
        }
        for idx in &mut self.remaining {
            *idx = remap_move_index(*idx, from, to);
        }
        for idx in &mut self.next_cycle {
            *idx = remap_move_index(*idx, from, to);
        }
    }

    pub fn on_remove_indices(&mut self, removed_indices: &[usize]) {
        let removed: BTreeSet<usize> = removed_indices
            .iter()
            .copied()
            .filter(|&i| i < self.queue_len)
            .collect();
        if removed.is_empty() {
            return;
        }

        let new_len = self.queue_len - removed.len();
        let remap = |old: usize| -> Option<usize> {
            if removed.contains(&old) {
                None
            } else {
                let shift = removed.range(..old).count();
                Some(old - shift)
            }
        };

        let old_cur = self.current_index;
        self.current_index = old_cur.and_then(remap);

        let mut new_history = Vec::with_capacity(self.history.len());
        let mut new_pos = 0usize;
        for (i, &old) in self.history.iter().enumerate() {
            if let Some(mapped) = remap(old) {
                new_history.push(mapped);
                if i <= self.history_pos {
                    new_pos = new_history.len() - 1;
                }
            }
        }
        self.history = new_history;
        self.history_pos = if self.history.is_empty() {
            0
        } else {
            new_pos.min(self.history.len() - 1)
        };

        self.remaining = self.remaining.iter().copied().filter_map(remap).collect();
        self.next_cycle = self.next_cycle.iter().copied().filter_map(remap).collect();
        self.queue_len = new_len;

        if self.queue_len == 0 {
            self.current_index = None;
            self.remaining.clear();
            self.next_cycle.clear();
        } else {
            self.ensure_next_cycle();
        }
    }
}

/// Outcome returned when removing indices from `PlaybackQueueReducer`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueRemoveOutcome {
    pub removed_count: usize,
    pub current_track_removed: bool,
    pub new_current_index: Option<usize>,
}

/// Unified queue state reducer synchronizing linear order, `ShuffleSession`, and `RepeatMode`.
#[derive(Debug, Clone, Default)]
pub struct PlaybackQueueReducer {
    pub queue: Vec<TrackMetadata>,
    pub current_index: Option<usize>,
    pub active_playlist_id: Option<String>,
    pub shuffle: bool,
    pub repeat_mode: RepeatMode,
    shuffle_session: ShuffleSession,
}

impl PlaybackQueueReducer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_shuffle_seed(seed: u64) -> Self {
        Self {
            shuffle_session: ShuffleSession::with_seed(seed),
            ..Self::default()
        }
    }

    pub fn set_queue(
        &mut self,
        tracks: Vec<TrackMetadata>,
        start_index: Option<usize>,
        active_playlist_id: Option<String>,
    ) {
        let len = tracks.len();
        self.queue = tracks;
        self.active_playlist_id = active_playlist_id;
        self.current_index = if len == 0 {
            None
        } else {
            start_index.map(|i| i.min(len - 1))
        };
        self.shuffle_session.reset(len, self.current_index);
    }

    pub fn insert_play_next(&mut self, track: TrackMetadata) -> usize {
        let insert_idx = match self.current_index {
            Some(cur) if cur + 1 <= self.queue.len() => cur + 1,
            _ => 0,
        };
        self.queue.insert(insert_idx, track);
        if let Some(cur) = self.current_index {
            if cur >= insert_idx {
                self.current_index = Some(cur + 1);
            }
        }
        self.shuffle_session.on_insert_play_next(insert_idx);
        insert_idx
    }

    pub fn add_to_queue(&mut self, track: TrackMetadata) -> usize {
        let end_idx = self.queue.len();
        self.queue.push(track);
        self.shuffle_session.on_add_to_queue_end(end_idx);
        end_idx
    }

    pub fn move_item(&mut self, from: usize, to: usize) -> AppResult<()> {
        if from >= self.queue.len() || to >= self.queue.len() {
            return Err(AppError::Validation(format!(
                "queue move index out of bounds: from={from}, to={to}, len={}",
                self.queue.len()
            )));
        }
        if from == to {
            return Ok(());
        }
        let item = self.queue.remove(from);
        self.queue.insert(to, item);
        if let Some(cur) = self.current_index {
            self.current_index = Some(remap_move_index(cur, from, to));
        }
        self.shuffle_session.on_move_item(from, to);
        Ok(())
    }

    pub fn remove_indices(&mut self, indices: &[usize]) -> QueueRemoveOutcome {
        let unique: BTreeSet<usize> = indices
            .iter()
            .copied()
            .filter(|&i| i < self.queue.len())
            .collect();
        if unique.is_empty() {
            return QueueRemoveOutcome {
                removed_count: 0,
                current_track_removed: false,
                new_current_index: self.current_index,
            };
        }

        let old_cur = self.current_index;
        let current_track_removed = old_cur.is_some_and(|c| unique.contains(&c));

        for &idx in unique.iter().rev() {
            self.queue.remove(idx);
        }

        let slice: Vec<usize> = unique.iter().copied().collect();
        self.shuffle_session.on_remove_indices(&slice);

        if self.queue.is_empty() {
            self.current_index = None;
        } else if let Some(old) = old_cur {
            if !current_track_removed {
                let shift = unique.range(..old).count();
                self.current_index = Some(old - shift);
            } else if self.shuffle {
                let next_idx = self.shuffle_session.next(self.repeat_mode).or_else(|| {
                    let fallback = old.min(self.queue.len() - 1);
                    self.shuffle_session.reset(self.queue.len(), Some(fallback));
                    Some(fallback)
                });
                self.current_index = next_idx;
            } else {
                let remaining_before = old - unique.range(..old).count();
                if remaining_before < self.queue.len() {
                    self.current_index = Some(remaining_before);
                } else if self.repeat_mode == RepeatMode::All {
                    self.current_index = Some(0);
                } else {
                    self.current_index = None;
                }
            }
        }

        QueueRemoveOutcome {
            removed_count: unique.len(),
            current_track_removed,
            new_current_index: self.current_index,
        }
    }

    pub fn jump_to_index(&mut self, index: usize) -> AppResult<&TrackMetadata> {
        if index >= self.queue.len() {
            return Err(AppError::Validation(format!(
                "queue index {index} out of bounds (len={})",
                self.queue.len()
            )));
        }
        self.current_index = Some(index);
        self.shuffle_session.jump_to(index);
        Ok(&self.queue[index])
    }

    pub fn toggle_shuffle(&mut self) -> bool {
        self.set_shuffle(!self.shuffle);
        self.shuffle
    }

    pub fn set_shuffle(&mut self, enabled: bool) {
        self.shuffle = enabled;
        if enabled {
            self.shuffle_session.reset(self.queue.len(), self.current_index);
        }
    }

    pub fn cycle_repeat(&mut self) -> RepeatMode {
        self.repeat_mode = match self.repeat_mode {
            RepeatMode::Off => RepeatMode::All,
            RepeatMode::All => RepeatMode::One,
            RepeatMode::One => RepeatMode::Off,
        };
        self.repeat_mode
    }

    pub fn set_repeat(&mut self, mode: RepeatMode) {
        self.repeat_mode = mode;
    }

    pub fn peek_next_index(&self) -> Option<usize> {
        if self.queue.is_empty() {
            return None;
        }
        if self.repeat_mode == RepeatMode::One {
            return self.current_index;
        }
        if self.shuffle {
            return self.shuffle_session.peek_next_index(self.repeat_mode);
        }
        match self.current_index {
            None => Some(0),
            Some(i) if i + 1 < self.queue.len() => Some(i + 1),
            Some(_) if self.repeat_mode == RepeatMode::All => Some(0),
            Some(_) => None,
        }
    }

    pub fn advance_next(&mut self, manual_skip: bool) -> Option<usize> {
        if self.queue.is_empty() {
            self.current_index = None;
            return None;
        }
        if !manual_skip && self.repeat_mode == RepeatMode::One {
            return self.current_index;
        }

        let effective_repeat = if manual_skip && self.repeat_mode == RepeatMode::One {
            RepeatMode::All
        } else {
            self.repeat_mode
        };

        let next = if self.shuffle {
            self.shuffle_session.next(effective_repeat)
        } else {
            match self.current_index {
                None => Some(0),
                Some(i) if i + 1 < self.queue.len() => Some(i + 1),
                Some(_) if effective_repeat == RepeatMode::All => Some(0),
                Some(_) => None,
            }
        };

        if let Some(idx) = next {
            self.current_index = Some(idx);
        }
        next
    }

    pub fn step_previous(&mut self) -> Option<usize> {
        if self.queue.is_empty() {
            return None;
        }
        if self.shuffle {
            if let Some(prev) = self.shuffle_session.previous() {
                self.current_index = Some(prev);
                return Some(prev);
            }
            return None;
        }

        let prev = match self.current_index {
            Some(i) if i > 0 => Some(i - 1),
            Some(0) if self.repeat_mode == RepeatMode::All => Some(self.queue.len() - 1),
            _ => None,
        };
        if let Some(idx) = prev {
            self.current_index = Some(idx);
        }
        prev
    }

    pub fn current_track(&self) -> Option<&TrackMetadata> {
        self.current_index.and_then(|idx| self.queue.get(idx))
    }

    /// Synchronizes an active playlist queue after drag-and-drop reordering without restarting playback.
    pub fn sync_playlist_order(
        &mut self,
        playlist_id: &str,
        ordered_tracks: Vec<TrackMetadata>,
    ) -> bool {
        if self.active_playlist_id.as_deref() != Some(playlist_id) {
            return false;
        }
        let current_key = self.current_track().map(|t| (t.id.clone(), t.canonical_key()));
        self.queue = ordered_tracks;
        self.current_index = current_key.and_then(|(cur_id, cur_canon)| {
            self.queue
                .iter()
                .position(|t| t.id == cur_id || t.canonical_key() == cur_canon)
        });
        if self.shuffle {
            self.shuffle_session.reset(self.queue.len(), self.current_index);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn make_track(id: &str) -> TrackMetadata {
        TrackMetadata {
            id: id.into(),
            title: format!("Track {id}"),
            artists: vec!["Artist".into()],
            album: "Album".into(),
            album_artist: String::new(),
            duration_seconds: 120.0,
            track_number: 1,
            total_tracks: 1,
            disc_number: 1,
            release_year: None,
            isrc: None,
            genre: None,
            cover_url: None,
            lyrics: None,
            source_url: None,
            source_id: Some(id.into()),
            source_provider: "test".into(),
            stream_id: Some(id.into()),
            local_path: None,
            lrc_path: None,
        }
    }

    #[test]
    fn shuffle_session_cycles_without_immediate_repeat_across_boundaries() {
        let mut session = ShuffleSession::with_seed(42);
        session.reset(5, Some(2));
        assert_eq!(session.current_index(), Some(2));

        let mut prev = 2usize;
        let mut cycle = vec![2usize];
        for _ in 0..4 {
            let peeked = session.peek_next_index(RepeatMode::All);
            let next = session.next(RepeatMode::All).expect("within first cycle");
            assert_eq!(peeked, Some(next));
            assert_ne!(next, prev, "must never repeat immediately");
            prev = next;
            cycle.push(next);
        }
        let uniq: HashSet<usize> = cycle.iter().copied().collect();
        assert_eq!(uniq.len(), 5, "first cycle must visit every index once");

        // Run 10 more full cycles verifying no immediate repeat across any boundary.
        for _ in 0..10 {
            let mut next_cycle = Vec::with_capacity(5);
            for _ in 0..5 {
                let peeked = session.peek_next_index(RepeatMode::All);
                let next = session.next(RepeatMode::All).expect("repeat all cycle");
                assert_eq!(peeked, Some(next));
                assert_ne!(next, prev, "must avoid immediate repeat across boundary");
                prev = next;
                next_cycle.push(next);
            }
            let uniq_cycle: HashSet<usize> = next_cycle.iter().copied().collect();
            assert_eq!(uniq_cycle.len(), 5);
        }
    }

    #[test]
    fn shuffle_session_preserves_exact_forward_and_backward_history() {
        let mut session = ShuffleSession::with_seed(99);
        session.reset(6, Some(0));

        let mut visited = vec![0usize];
        for _ in 0..4 {
            let peek = session.peek_next_index(RepeatMode::Off).expect("peek");
            let next = session.next(RepeatMode::Off).expect("next");
            assert_eq!(peek, next);
            visited.push(next);
        }

        // Go back twice: visited[3] then visited[2].
        assert_eq!(session.previous(), Some(visited[3]));
        assert_eq!(session.previous(), Some(visited[2]));

        // Forward must replay exact visited[3], then visited[4].
        assert_eq!(session.peek_next_index(RepeatMode::Off), Some(visited[3]));
        assert_eq!(session.next(RepeatMode::Off), Some(visited[3]));
        assert_eq!(session.peek_next_index(RepeatMode::Off), Some(visited[4]));
        assert_eq!(session.next(RepeatMode::Off), Some(visited[4]));

        // Exhaust final item in cycle -> Off returns None.
        let last = session.next(RepeatMode::Off).expect("6th item");
        visited.push(last);
        assert_eq!(visited.iter().copied().collect::<HashSet<_>>().len(), 6);
        assert_eq!(session.peek_next_index(RepeatMode::Off), None);
        assert_eq!(session.next(RepeatMode::Off), None);
    }

    #[test]
    fn shuffle_session_handles_insert_add_move_and_remove() {
        let mut session = ShuffleSession::with_seed(7);
        session.reset(4, Some(1));
        let first_next = session.next(RepeatMode::Off).expect("next");

        // Insert Play Next right after current index (first_next + 1).
        let insert_at = first_next + 1;
        session.on_insert_play_next(insert_at);
        assert_eq!(session.peek_next_index(RepeatMode::Off), Some(insert_at));
        assert_eq!(session.next(RepeatMode::Off), Some(insert_at));

        // Previous must return to first_next (even if shifted? insert_at > first_next so unchanged).
        assert_eq!(session.previous(), Some(first_next));
        assert_eq!(session.next(RepeatMode::Off), Some(insert_at));

        // Add to queue end (now len 5 -> index 5).
        session.on_add_to_queue_end(5);
        assert_eq!(session.current_index(), Some(insert_at));

        // Move current item from `insert_at` to `0`.
        session.on_move_item(insert_at, 0);
        assert_eq!(session.current_index(), Some(0));

        // Remove index 0 -> current becomes None.
        session.on_remove_indices(&[0]);
        assert_eq!(session.current_index(), None);
    }

    #[test]
    fn playback_queue_reducer_coordinates_linear_shuffle_repeat_and_mutations() {
        let mut r = PlaybackQueueReducer::with_shuffle_seed(123);
        r.set_queue(
            vec![make_track("a"), make_track("b"), make_track("c")],
            Some(0),
            Some("pl-1".into()),
        );
        assert_eq!(r.current_track().map(|t| t.id.as_str()), Some("a"));
        assert_eq!(r.peek_next_index(), Some(1));

        // Insert play next inserts right after current (index 1).
        let inserted_idx = r.insert_play_next(make_track("x"));
        assert_eq!(inserted_idx, 1);
        assert_eq!(r.queue.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), vec!["a", "x", "b", "c"]);
        assert_eq!(r.advance_next(false), Some(1));
        assert_eq!(r.current_track().map(|t| t.id.as_str()), Some("x"));

        // Add to end.
        let end_idx = r.add_to_queue(make_track("z"));
        assert_eq!(end_idx, 4);

        // Move "z" (4) to index 2.
        r.move_item(4, 2).expect("move item");
        assert_eq!(
            r.queue.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["a", "x", "z", "b", "c"]
        );
        assert_eq!(r.current_index, Some(1));

        // Cycle repeat: Off -> All -> One -> Off.
        assert_eq!(r.cycle_repeat(), RepeatMode::All);
        assert_eq!(r.cycle_repeat(), RepeatMode::One);
        // Auto-advance repeats One; manual skip advances to next track.
        assert_eq!(r.advance_next(false), Some(1));
        assert_eq!(r.advance_next(true), Some(2));
        assert_eq!(r.cycle_repeat(), RepeatMode::Off);

        // Toggle shuffle ON anchored at current index 2.
        assert!(r.toggle_shuffle());
        let peeked = r.peek_next_index().expect("shuffle peek");
        assert_ne!(peeked, 2);

        // Removing current index (2) reports current_track_removed and resolves next valid index.
        let outcome = r.remove_indices(&[2]);
        assert!(outcome.current_track_removed);
        assert_eq!(outcome.removed_count, 1);
        assert!(outcome.new_current_index.is_some());
    }
}
