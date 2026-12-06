//! Bounded, zero-copy terminal replay buffer.
//!
//! `Bytes` chunks are kept by reference; trimming a long-lived session slices
//! the front chunk instead of copying the tail. The buffer is bounded by
//! `capacity`, so memory per session is predictable regardless of how much a
//! remote command prints.

use std::collections::VecDeque;

use bytes::Bytes;

#[derive(Debug)]
pub struct OutputRing {
    chunks: VecDeque<Bytes>,
    len: u64,
    retained: u64,
    capacity: usize,
}

impl OutputRing {
    pub fn new(capacity: usize) -> Self {
        Self {
            chunks: VecDeque::new(),
            len: 0,
            retained: 0,
            capacity: capacity.max(1),
        }
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Oldest byte offset still retained.
    pub fn start_offset(&self) -> u64 {
        self.len
            .saturating_sub(self.chunks.iter().map(|c| c.len() as u64).sum::<u64>())
    }

    pub fn append(&mut self, data: Bytes) {
        if data.is_empty() {
            return;
        }
        self.len += data.len() as u64;
        self.retained += data.len() as u64;
        self.chunks.push_back(data);
        self.trim();
    }

    fn trim(&mut self) {
        let mut retained: u64 = self.chunks.iter().map(|c| c.len() as u64).sum();
        while retained > self.capacity as u64 {
            let excess = retained - self.capacity as u64;
            let front = self
                .chunks
                .front_mut()
                .expect("retained bytes always have a chunk");
            if front.len() as u64 <= excess {
                retained -= front.len() as u64;
                self.chunks.pop_front();
            } else {
                let drop = excess as usize;
                *front = front.slice(drop..);
                break;
            }
        }
    }

    /// Chunks beginning at `offset`, with the absolute end offset of each
    /// chunk. Returns `None` when the browser has fallen behind the retained
    /// window; the caller must send a reset snapshot instead.
    pub fn chunks_from(&self, offset: u64) -> Option<Vec<(u64, Bytes)>> {
        let start = self.start_offset();
        if offset < start || offset > self.len {
            return None;
        }
        let mut skip = (offset - start) as usize;
        let mut out = Vec::new();
        let mut cursor = start;
        for chunk in &self.chunks {
            cursor += chunk.len() as u64;
            if skip >= chunk.len() {
                skip -= chunk.len();
                continue;
            }
            let piece = chunk.slice(skip..);
            skip = 0;
            out.push((cursor, piece));
        }
        Some(out)
    }

    pub fn snapshot(&self) -> Bytes {
        let mut out = Vec::with_capacity(self.retained as usize);
        for chunk in &self.chunks {
            out.extend_from_slice(chunk);
        }
        Bytes::from(out)
    }
}

/// Remove orphaned alternate-screen content from a truncated replay buffer.
/// If the retained bytes start inside an alt-screen session, everything up to
/// the last unmatched exit is dropped so a fresh terminal does not paint
/// vim/top contents onto the main screen.
pub fn sanitize_replay(buf: &[u8]) -> Bytes {
    const ENTERS: [&[u8]; 3] = [b"\x1b[?1049h", b"\x1b[?47h", b"\x1b[?1047h"];
    const EXITS: [&[u8]; 3] = [b"\x1b[?1049l", b"\x1b[?47l", b"\x1b[?1047l"];
    let mut events: Vec<(usize, bool, usize)> = Vec::new();
    for seq in ENTERS {
        let mut start = 0;
        while let Some(index) = find(&buf[start..], seq) {
            let pos = start + index;
            events.push((pos, true, seq.len()));
            start = pos + seq.len();
        }
    }
    for seq in EXITS {
        let mut start = 0;
        while let Some(index) = find(&buf[start..], seq) {
            let pos = start + index;
            events.push((pos, false, seq.len()));
            start = pos + seq.len();
        }
    }
    if events.is_empty() {
        return Bytes::copy_from_slice(buf);
    }
    events.sort_unstable();
    let mut depth = 0i32;
    let mut trim_to = 0usize;
    for (pos, is_enter, len) in events {
        if is_enter {
            depth += 1;
        } else if depth > 0 {
            depth -= 1;
        } else {
            trim_to = pos + len;
        }
    }
    if trim_to > 0 {
        Bytes::copy_from_slice(&buf[trim_to..])
    } else {
        Bytes::copy_from_slice(buf)
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn ring_bounds_memory_and_tracks_offsets() {
        let mut ring = OutputRing::new(8);
        ring.append(Bytes::from_static(b"abcd"));
        ring.append(Bytes::from_static(b"efgh"));
        assert_eq!(ring.len(), 8);
        assert_eq!(ring.start_offset(), 0);
        let skipped = ring.chunks_from(2).unwrap();
        assert_eq!(skipped.iter().map(|(_, c)| c.len()).sum::<usize>(), 6);
        ring.append(Bytes::from_static(b"ijkl"));
        assert_eq!(ring.len(), 12);
        assert_eq!(ring.start_offset(), 4);
        let chunks = ring.chunks_from(4).unwrap();
        assert_eq!(chunks.iter().map(|(_, c)| c.len()).sum::<usize>(), 8);
        assert_eq!(chunks.last().unwrap().0, 12);
        assert!(ring.chunks_from(0).is_none());
        assert!(ring.chunks_from(13).is_none());
    }

    #[test]
    fn empty_ring_and_empty_append_are_noops() {
        let mut ring = OutputRing::new(0);
        assert!(ring.is_empty());
        assert_eq!(ring.len(), 0);
        assert_eq!(ring.start_offset(), 0);
        ring.append(Bytes::new());
        assert!(ring.is_empty());
        assert_eq!(ring.chunks_from(0).unwrap().len(), 0);
        assert_eq!(&ring.snapshot()[..], b"");
    }

    #[test]
    fn trims_within_a_single_chunk() {
        let mut ring = OutputRing::new(4);
        ring.append(Bytes::from_static(b"0123456789"));
        assert_eq!(ring.len(), 10);
        assert_eq!(ring.start_offset(), 6);
        assert_eq!(&ring.snapshot()[..], b"6789");
    }

    #[test]
    fn sanitize_strips_orphaned_alt_screen() {
        assert_eq!(&sanitize_replay(b"plain")[..], b"plain");
        assert_eq!(&sanitize_replay(b"orphan\x1b[?1049lkeep")[..], b"keep");
        assert_eq!(
            &sanitize_replay(b"\x1b[?1049hentry\x1b[?1049lexit")[..],
            b"\x1b[?1049hentry\x1b[?1049lexit"
        );
        assert_eq!(
            &sanitize_replay(b"\x1b[?1049lold\x1b[?1049lnew\x1b[?47lnewer")[..],
            b"newer"
        );
        assert_eq!(
            &sanitize_replay(b"before\x1b[?1049hafter")[..],
            b"before\x1b[?1049hafter"
        );
        assert_eq!(
            &sanitize_replay(b"\x1b[?1049hentry\x1b[?1049lexit")[..],
            b"\x1b[?1049hentry\x1b[?1049lexit"
        );
    }
}
