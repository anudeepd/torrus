use super::*;

#[test]
fn trim_updates_retained_byte_count() {
    let mut ring = OutputRing::new(5);
    ring.append(Bytes::from_static(b"abcd"));
    ring.append(Bytes::from_static(b"efgh"));
    assert_eq!(ring.retained, 5);
    assert_eq!(ring.start_offset(), 3);
    ring.append(Bytes::from_static(b"ijk"));
    assert_eq!(ring.retained, 5);
    assert_eq!(ring.start_offset(), 6);
}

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
fn find_handles_empty_and_short_inputs() {
    assert_eq!(find(b"", b""), None);
    assert_eq!(find(b"ab", b"abc"), None);
    assert_eq!(find(b"abc", b"b"), Some(1));
    assert_eq!(find(b"abc", b"d"), None);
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
