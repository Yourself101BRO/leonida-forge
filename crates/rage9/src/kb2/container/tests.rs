//! Synthetic payloads for the packet accessor.

use super::*;

const TRACKS: u32 = 1;
const FRAMES: u32 = 2;

fn put(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

/// Two frames: the first carries one audio record and a video packet, the
/// second has an empty record.
fn payload() -> Vec<u8> {
    let descriptors = HEADER_LEN + AUDIO_ARRAY_LEN * TRACKS as usize;
    let table_end = descriptors + (FRAMES as usize + 1) * INDEX_LEN;
    let first = table_end;
    let second = first + 16;
    let end = second + 8;

    let mut bytes = vec![0u8; end];
    bytes[..4].copy_from_slice(&MAGIC_N);
    put(&mut bytes, 0x04, (end - 8) as u32);
    put(&mut bytes, 0x08, FRAMES);
    put(&mut bytes, 0x0C, 0x40);
    put(&mut bytes, 0x10, FRAMES);
    put(&mut bytes, 0x14, 64);
    put(&mut bytes, 0x18, 48);
    put(&mut bytes, 0x1C, 30);
    put(&mut bytes, 0x20, 1);
    put(&mut bytes, 0x24, 0x0004_0012);
    put(&mut bytes, 0x28, TRACKS);
    put(&mut bytes, 0x2C, 0x87E6_0C20);

    // Descriptor arrays: largest decoded record, rate and flags, identifier.
    put(&mut bytes, HEADER_LEN, 100);
    put(
        &mut bytes,
        HEADER_LEN + 4,
        u32::from(48_000u16) | 0x3000_0000,
    );
    put(&mut bytes, HEADER_LEN + 8, 0);

    put(&mut bytes, descriptors, first as u32 | 1);
    put(&mut bytes, descriptors + 4, second as u32);
    put(&mut bytes, descriptors + 8, end as u32);

    // Frame 0: one audio record of eight bytes, then a four byte video packet.
    put(&mut bytes, first, 8);
    put(&mut bytes, first + 4, 16);
    bytes[first + 8..first + 12].copy_from_slice(b"adta");
    bytes[first + 12..second].copy_from_slice(b"vid0");
    // Frame 1: an empty record, then a four byte video packet.
    put(&mut bytes, second, 0);
    bytes[second + 4..end].copy_from_slice(b"vid1");
    bytes
}

#[test]
fn header_fields_come_from_the_payload() {
    let payload = payload();
    let container = Container::parse(&payload, &Limits::default()).expect("parses");
    let header = container.header();
    assert_eq!(header.variant, Variant::N);
    assert_eq!(header.codec_tag, MAGIC_N);
    assert_eq!((header.width, header.height), (64, 48));
    assert_eq!(header.frame_count, FRAMES);
    assert_eq!(header.extradata, 0x0004_0012u32.to_le_bytes());
    assert_eq!(header.rate(), Some(30.0));
}

#[test]
fn audio_descriptors_name_the_transform_and_channels() {
    let payload = payload();
    let container = Container::parse(&payload, &Limits::default()).expect("parses");
    let track = container
        .audio_tracks()
        .first()
        .copied()
        .expect("one track");
    assert_eq!(track.rate, 48_000);
    assert_eq!(track.channels, 2);
    assert!(track.dct);
    assert_eq!(track.max_decoded, 100);
    assert_eq!(track.id, 0);
}

#[test]
fn a_frame_separates_audio_records_from_the_video_packet() {
    let payload = payload();
    let container = Container::parse(&payload, &Limits::default()).expect("parses");
    let frame = container.frame(0).expect("frame zero");
    assert_eq!(frame.index, 0);
    assert!(frame.independent);
    assert_eq!(frame.audio, vec![&b"\x10\0\0\0adta"[..]]);
    assert_eq!(frame.video, b"vid0");

    let frame = container.frame(1).expect("frame one");
    assert!(!frame.independent);
    assert_eq!(frame.audio, vec![&b""[..]]);
    assert_eq!(frame.video, b"vid1");
}

#[test]
fn the_first_frame_is_independent_even_without_the_marker() {
    let mut payload = payload();
    let descriptors = HEADER_LEN + AUDIO_ARRAY_LEN * TRACKS as usize;
    let entry = u32::from_le_bytes(payload[descriptors..descriptors + 4].try_into().unwrap());
    put(&mut payload, descriptors, entry & !1);
    let container = Container::parse(&payload, &Limits::default()).expect("parses");
    assert!(container.is_independent(0));
    assert!(!container.is_independent(1));
}

#[test]
fn a_frame_past_the_count_is_refused() {
    let payload = payload();
    let container = Container::parse(&payload, &Limits::default()).expect("parses");
    assert!(container.frame(FRAMES).is_err());
}

#[test]
fn a_truncated_payload_is_refused() {
    let payload = payload();
    for cut in [0, 4, HEADER_LEN - 1, HEADER_LEN + 4, payload.len() - 4] {
        let error = Container::parse(&payload[..cut], &Limits::default());
        assert!(error.is_err(), "a {cut} byte prefix parsed");
    }
}

#[test]
fn another_signature_is_refused() {
    let mut payload = payload();
    payload[..4].copy_from_slice(b"BIKi");
    assert!(matches!(
        Container::parse(&payload, &Limits::default()),
        Err(Error::NotKB2)
    ));
}

#[test]
fn an_audio_record_past_the_frame_is_refused() {
    let mut payload = payload();
    let descriptors = HEADER_LEN + AUDIO_ARRAY_LEN * TRACKS as usize;
    let table_end = descriptors + (FRAMES as usize + 1) * INDEX_LEN;
    put(&mut payload, table_end, 4096);
    let container = Container::parse(&payload, &Limits::default()).expect("parses");
    assert!(container.frame(0).is_err());
}
