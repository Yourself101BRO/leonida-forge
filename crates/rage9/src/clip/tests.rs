//! Tests on synthetic clip dictionaries and animation blocks.

use super::*;

const SYSTEM_BASE: u64 = 0x5000_0000;

/// A tiny system-segment layout helper: allocate, write, and patch pointers.
struct Builder {
    bytes: Vec<u8>,
}

impl Builder {
    fn new(start: usize) -> Self {
        Self {
            bytes: vec![0u8; start],
        }
    }

    fn alloc(&mut self, len: usize, align: usize) -> usize {
        let at = self.bytes.len().next_multiple_of(align.max(1));
        self.bytes.resize(at + len, 0);
        at
    }

    fn u16(&mut self, at: usize, value: u16) {
        self.bytes[at..at + 2].copy_from_slice(&value.to_le_bytes());
    }

    fn u32(&mut self, at: usize, value: u32) {
        self.bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn f32(&mut self, at: usize, value: f32) {
        self.u32(at, value.to_bits());
    }

    fn pointer(&mut self, at: usize, target: usize) {
        self.bytes[at..at + 8].copy_from_slice(&(SYSTEM_BASE | target as u64).to_le_bytes());
    }

    fn text(&mut self, text: &str) -> usize {
        let at = self.alloc(text.len() + 1, 1);
        self.bytes[at..at + text.len()].copy_from_slice(text.as_bytes());
        at
    }

    /// Appends the page map and returns the completed segment.
    fn finish(mut self) -> Vec<u8> {
        let map = self.alloc(24, 8);
        self.bytes[map + 8] = 1;
        self.pointer(8, map);
        self.bytes
    }
}

/// One class-5 channel: slot, index width, value width, table values, quantum,
/// offset, and the index each frame selects.
type Class5 = (u16, u32, u32, Vec<u32>, f32, f32, Vec<u32>);

/// One class-4 channel: slot, bit width, quantum, offset, and the raw value of
/// each frame.
type Class4 = (u16, u32, f32, f32, Vec<u32>);

/// Which constant classes a synthetic block carries.
#[derive(Default)]
struct BlockSpec {
    frames: u16,
    class0: Vec<(u16, [f32; 3])>,
    class1: Vec<(u16, [f32; 3])>,
    class2: Vec<(u16, f32)>,
    class4: Vec<Class4>,
    class5: Vec<Class5>,
    class7: Vec<u16>,
    class8: Vec<u16>,
    class10: Vec<(u16, Vec<u8>)>,
    /// Overrides the header's frame-bit count.
    frame_bits: Option<u16>,
    /// Overrides one class count word.
    bad_count: Option<(usize, u16)>,
    /// Overrides the descriptor byte count.
    bad_descriptors: Option<u32>,
}

fn bit_count(value: u32) -> usize {
    32 - value.leading_zeros() as usize
}

fn push_bits(bytes: &mut Vec<u8>, bit: &mut usize, value: u32, width: usize) {
    for index in 0..width {
        if (value >> index) & 1 == 1 {
            let at = (*bit + index) / 8;
            if at >= bytes.len() {
                bytes.resize(at + 1, 0);
            }
            bytes[at] |= 1 << ((*bit + index) % 8);
        }
    }
    *bit += width;
}

/// Writes a block and returns `(offset, block bytes)` appended at `at`.
fn write_block(state: &mut Builder, at: usize, spec: &BlockSpec, tracks: usize) -> usize {
    let mut descriptors: Vec<u8> = Vec::new();
    let mut counts = [0u16; CLASS_COUNT];
    counts[0] = spec.class0.len() as u16;
    counts[1] = spec.class1.len() as u16;
    counts[2] = spec.class2.len() as u16;
    counts[4] = spec.class4.len() as u16;
    counts[5] = spec.class5.len() as u16;
    counts[7] = spec.class7.len() as u16;
    counts[8] = spec.class8.len() as u16;
    counts[10] = spec.class10.len() as u16;
    if let Some((class, value)) = spec.bad_count {
        counts[class] = value;
    }
    let mut push = |bytes: &[u8]| descriptors.extend_from_slice(bytes);
    for &(_, values) in &spec.class0 {
        for value in values {
            push(&value.to_le_bytes());
        }
    }
    for &(_, values) in &spec.class1 {
        for value in values {
            push(&value.to_le_bytes());
        }
    }
    for &(_, value) in &spec.class2 {
        push(&value.to_le_bytes());
    }
    for &(_, bits, quantum, offset, _) in &spec.class4 {
        push(&bits.to_le_bytes());
        push(&quantum.to_le_bytes());
        push(&offset.to_le_bytes());
    }
    for &(_, index_bits, value_bits, ref table, quantum, offset, _) in &spec.class5 {
        push(&index_bits.to_le_bytes());
        push(&value_bits.to_le_bytes());
        let dwords = (table.len() * value_bits as usize).div_ceil(32) as u32;
        push(&dwords.to_le_bytes());
        push(&quantum.to_le_bytes());
        push(&offset.to_le_bytes());
        let mut packed = Vec::new();
        let mut bit = 0;
        for &value in table {
            push_bits(&mut packed, &mut bit, value, value_bits as usize);
        }
        packed.resize(dwords as usize * 4, 0);
        push(&packed);
    }
    for (_, raw) in &spec.class10 {
        push(raw);
    }
    let descriptor_bytes = descriptors.len();
    let bits = spec
        .class4
        .iter()
        .map(|entry| entry.1 as usize)
        .sum::<usize>();
    let index_bits = spec
        .class5
        .iter()
        .map(|entry| entry.1 as usize)
        .sum::<usize>();
    let stride = (bits + index_bits).div_ceil(32) * 4;
    let frames = spec.frames as usize;

    let mut stream = vec![0u8; frames * stride];
    for frame in 0..frames {
        let mut bit = 0usize;
        let base = frame * stride;
        for &(_, width, _, _, ref values) in &spec.class4 {
            let value = *values.get(frame).unwrap_or(&0);
            let mut target = stream[base..base + stride].to_vec();
            let mut local = bit;
            push_bits(&mut target, &mut local, value, width as usize);
            stream[base..base + stride].copy_from_slice(&target);
            bit += width as usize;
        }
        for &(_, width, _, _, _, _, ref values) in &spec.class5 {
            let value = *values.get(frame).unwrap_or(&0);
            let mut target = stream[base..base + stride].to_vec();
            let mut local = bit;
            push_bits(&mut target, &mut local, value, width as usize);
            stream[base..base + stride].copy_from_slice(&target);
            bit += width as usize;
        }
    }

    let mut table = Vec::new();
    for (class, &count) in counts.iter().enumerate() {
        if count == 0 {
            continue;
        }
        let slots: Vec<u16> = match class {
            0 => spec.class0.iter().map(|entry| entry.0).collect(),
            1 => spec.class1.iter().map(|entry| entry.0).collect(),
            2 => spec.class2.iter().map(|entry| entry.0).collect(),
            4 => spec.class4.iter().map(|entry| entry.0).collect(),
            5 => spec.class5.iter().map(|entry| entry.0).collect(),
            7 => spec.class7.clone(),
            8 => spec.class8.clone(),
            10 => spec.class10.iter().map(|entry| entry.0).collect(),
            _ => Vec::new(),
        };
        for slot in slots {
            table.extend_from_slice(&slot.to_le_bytes());
        }
        while table.len() % 8 != 0 {
            table.extend_from_slice(&(tracks as u16 * 4).to_le_bytes());
        }
    }
    let counts_bytes = 22;
    let index_end =
        BLOCK_HEADER_LEN + descriptor_bytes + frames * stride + counts_bytes + table.len();
    let payload = index_end - BLOCK_HEADER_LEN;

    let write = |field: &mut [u8], value: u32| field.copy_from_slice(&value.to_le_bytes());
    let mut header = vec![0u8; BLOCK_HEADER_LEN];
    write(&mut header[0x00..0x04], 0x1234_5678);
    write(&mut header[0x04..0x08], payload as u32);
    let descriptor_word = spec.bad_descriptors.unwrap_or(descriptor_bytes as u32);
    write(&mut header[0x0C..0x10], descriptor_word);
    write(&mut header[0x10..0x14], index_end as u32);
    header[0x14..0x16].copy_from_slice(&BLOCK_VERSION.to_le_bytes());
    header[0x16..0x18].copy_from_slice(&(frames as u16).to_le_bytes());
    header[0x18..0x1A].copy_from_slice(&(stride as u16).to_le_bytes());
    let frame_bits = spec.frame_bits.unwrap_or(bits as u16);
    header[0x1C..0x1E].copy_from_slice(&frame_bits.to_le_bytes());
    header[0x1E] = CLASS_COUNT as u8;
    state.bytes[at..at + BLOCK_HEADER_LEN].copy_from_slice(&header);
    let mut cursor = at + BLOCK_HEADER_LEN;
    state.bytes[cursor..cursor + descriptor_bytes].copy_from_slice(&descriptors);
    cursor += descriptor_bytes;
    state.bytes[cursor..cursor + stream.len()].copy_from_slice(&stream);
    cursor += stream.len();
    for (index, value) in counts.iter().enumerate() {
        state.u16(cursor + index * 2, *value);
    }
    cursor += counts_bytes;
    state.bytes[cursor..cursor + table.len()].copy_from_slice(&table);
    at
}

struct ClipSpec {
    name: &'static str,
    duration: f32,
    animation_key: u32,
    start: f32,
    end: f32,
    rate: f32,
}

struct AnimationSpec {
    key: u32,
    name: &'static str,
    frames: u16,
    duration: f32,
    tracks: Vec<Track>,
    blocks: Vec<BlockSpec>,
}

/// Builds a dictionary with one clip and one animation.
fn fixture(clip: ClipSpec, animation: AnimationSpec) -> Vec<u8> {
    let mut state = Builder::new(0x80);
    let dictionary_name_at = state.text("test@dictionary");
    let clip_name_at = state.text(clip.name);
    let animation_name_at = state.text(animation.name);
    let animation_dictionary_name_at = state.text("test@dictionary-0");

    let buckets = state.alloc(8, 8);
    let node = state.alloc(NODE_LEN, 8);
    let holder = state.alloc(16, 8);
    let bindings = state.alloc(BINDING_LEN, 8);
    let clip_at = state.alloc(HEADER_LEN, 8);
    let animation_record = state.alloc(0x70, 8);
    let track_array = state.alloc(animation.tracks.len() * TRACK_LEN, 8);
    let block_array = state.alloc(8 * animation.blocks.len().max(1), 8);
    let block_at = state.alloc(0x400 * animation.blocks.len().max(1), 8);
    let animation_buckets = state.alloc(8, 8);
    let animation_node = state.alloc(NODE_LEN, 8);
    let animation_dictionary = state.alloc(0x60, 8);
    let dictionary_array = state.alloc(ANIMATION_DICTIONARY_LEN, 8);

    // Head.
    state.pointer(0x38, dictionary_name_at);
    state.u16(0x40, 15);
    state.u16(0x42, 16);
    state.pointer(0x48, buckets);
    state.u32(0x50, 1);
    state.u32(0x58, 1);
    state.u32(0x68, 0x0BAD_F00D);
    state.u32(0x6C, 2);
    state.pointer(0x70, dictionary_array);
    state.u16(0x78, 1);
    state.u16(0x7A, 1);

    // Clip map.
    state.pointer(buckets, node);
    state.u32(node, 0xC0DE_1234);
    state.pointer(node + 8, clip_at);
    // Clip record.
    state.u32(clip_at + 0x10, 1);
    state.pointer(clip_at + 0x28, clip_name_at);
    state.u16(clip_at + 0x30, clip.name.len() as u16);
    state.u16(clip_at + 0x32, clip.name.len() as u16 + 1);
    state.u32(clip_at + 0x34, 1);
    state.u32(clip_at + 0x58, 0xC0DE_1234);
    state.u32(clip_at + 0x5C, 0x0BAD_F00D);
    state.pointer(clip_at + 0x68, holder);
    state.u16(clip_at + 0x70, 1);
    state.u16(clip_at + 0x72, 1);
    state.f32(clip_at + 0x78, clip.duration);
    // Binding holder and entry.
    state.pointer(holder, bindings);
    state.u16(holder + 8, 1);
    state.u16(holder + 10, 1);
    state.pointer(bindings, animation_record);
    state.u32(bindings + 8, clip.animation_key);
    state.f32(bindings + 0x28, clip.start);
    state.f32(bindings + 0x2C, clip.end);
    state.f32(bindings + 0x30, clip.rate);

    // Animation dictionary array and object.
    state.pointer(dictionary_array, animation_dictionary);
    state.u32(dictionary_array + 8, 0x1111_2222);
    state.u32(dictionary_array + 12, 1);
    state.pointer(animation_dictionary + 0x38, animation_dictionary_name_at);
    state.pointer(animation_dictionary + 0x48, animation_buckets);
    state.u32(animation_dictionary + 0x50, 1);
    state.u32(animation_dictionary + 0x58, 1);
    state.pointer(animation_buckets, animation_node);
    state.u32(animation_node, animation.key);
    state.pointer(animation_node + 8, animation_record);

    // Animation record.
    state.u16(animation_record + 0x20, 0x0140);
    state.u16(animation_record + 0x24, animation.frames);
    state.u16(animation_record + 0x26, 15);
    state.f32(animation_record + 0x28, animation.duration);
    state.u32(animation_record + 0x2C, 0x5EED_0001);
    state.pointer(animation_record + 0x30, animation_name_at);
    state.pointer(animation_record + 0x50, block_array);
    state.u16(animation_record + 0x58, animation.blocks.len() as u16);
    state.u16(animation_record + 0x5A, animation.blocks.len() as u16);
    state.pointer(animation_record + 0x60, track_array);
    state.u16(animation_record + 0x68, animation.tracks.len() as u16);
    state.u16(animation_record + 0x6A, animation.tracks.len() as u16);
    for (index, track) in animation.tracks.iter().enumerate() {
        let record = track_array + index * TRACK_LEN;
        state.u32(record, track.target);
        state.u32(record + 4, track.channel_key);
        let stored = match track.value {
            ValueType::Quaternion => 0,
            ValueType::Vector3 => 2,
            ValueType::Float => 4,
            ValueType::Other(value) => value,
        };
        state.u32(record + 8, stored);
    }
    let track_count = animation.tracks.len();
    for (index, block) in animation.blocks.iter().enumerate() {
        let at = block_at + index * 0x400;
        state.pointer(block_array + index * 8, at);
        write_block(&mut state, at, block, track_count);
    }
    state.finish()
}

fn rotation_track(target: u32) -> Track {
    Track {
        target,
        channel_key: CHANNEL_BONE_ROTATION,
        channel: Channel::BoneRotation,
        value: ValueType::Quaternion,
    }
}

fn translation_track(target: u32) -> Track {
    Track {
        target,
        channel_key: CHANNEL_BONE_TRANSLATION,
        channel: Channel::BoneTranslation,
        value: ValueType::Vector3,
    }
}

fn simple_fixture(block: BlockSpec, frames: u16, duration: f32) -> Vec<u8> {
    fixture(
        ClipSpec {
            name: "pack:/test_clip.clip",
            duration,
            animation_key: 0xAAAA_0001,
            start: 0.0,
            end: duration,
            rate: 1.0,
        },
        AnimationSpec {
            key: 0xAAAA_0001,
            name: "pack:/test.anim",
            frames,
            duration,
            tracks: vec![rotation_track(0x6686_685C), translation_track(0x3314_F242)],
            blocks: vec![block],
        },
    )
}

fn three_frames() -> Vec<u8> {
    simple_fixture(
        BlockSpec {
            frames: 3,
            class0: vec![(0, [0.0, 0.0, 0.0])],
            class1: vec![(4, [1.0, 2.0, 3.0])],
            ..BlockSpec::default()
        },
        3,
        0.2,
    )
}

#[test]
fn reads_a_dictionary_clip_and_animation() {
    let system = three_frames();
    let dictionary = read_dictionary(&system).unwrap();
    assert_eq!(dictionary.name.as_deref(), Some("test@dictionary"));
    assert_eq!(dictionary.key, Some(0x0BAD_F00D));
    assert!(dictionary.complete, "{:?}", dictionary.issues);
    assert_eq!(dictionary.clips.len(), 1);
    let clip = &dictionary.clips[0];
    assert_eq!(clip.form, ClipForm::Path);
    assert_eq!(clip.name.as_deref(), Some("pack:/test_clip.clip"));
    assert_eq!(clip.duration, Some(0.2));
    assert_eq!(clip.bindings.len(), 1);
    assert!((clip.bindings[0].duration() - 0.2).abs() < 1e-6);
    assert!(clip.sampling_eligible());
    assert_eq!(dictionary.animations.len(), 1);

    let animation = read_animation(
        &system,
        dictionary.animations[0].at,
        dictionary.animations[0].key,
    )
    .unwrap();
    assert_eq!(animation.name.as_deref(), Some("pack:/test.anim"));
    assert_eq!(animation.frame_count, 3);
    assert_eq!(animation.tracks.len(), 2);
    assert!(animation.timing_consistent);
    assert_eq!(animation.issues, Vec::new());
    assert_eq!(animation.sample_interval(), Some(0.1));
    assert_eq!(animation.sample_time(0), Some(0.0));
    assert!((animation.sample_time(2).unwrap() - 0.2).abs() < 1e-6);
    assert_eq!(animation.samples[0].len(), 3);
    match &animation.samples[1] {
        TrackValues::Vector3(values) => {
            assert_eq!(values[0], [1.0, 2.0, 3.0]);
            assert_eq!(values[2], [1.0, 2.0, 3.0]);
        }
        other => panic!("expected a vector track, got {other:?}"),
    }
}

#[test]
fn constant_classes_fill_their_slots() {
    let system = simple_fixture(
        BlockSpec {
            frames: 2,
            class0: vec![(0, [0.0, 0.0, 0.0])],
            class1: vec![(4, [0.25, -0.5, 1.5])],
            ..BlockSpec::default()
        },
        2,
        0.1,
    );
    let dictionary = read_dictionary(&system).unwrap();
    let animation = read_animation(&system, dictionary.animations[0].at, 0).unwrap();
    match &animation.samples[0] {
        TrackValues::Quaternion(values) => {
            assert_eq!(values[0], [0.0, 0.0, 0.0, 1.0]);
            assert_eq!(values[1], [0.0, 0.0, 0.0, 1.0]);
        }
        other => panic!("expected a quaternion track, got {other:?}"),
    }
    assert_eq!(animation.blocks[0].encodings, vec![0, 1]);
}

#[test]
fn per_frame_quantized_values_are_reconstructed() {
    let system = simple_fixture(
        BlockSpec {
            frames: 4,
            class4: vec![(0, 3, 0.25, -1.0, vec![0, 1, 2, 7])],
            ..BlockSpec::default()
        },
        4,
        0.3,
    );
    let dictionary = read_dictionary(&system).unwrap();
    let animation = read_animation(&system, dictionary.animations[0].at, 0).unwrap();
    match &animation.samples[0] {
        TrackValues::Quaternion(values) => {
            let x: Vec<f32> = values.iter().map(|value| value[0]).collect();
            for (index, expected) in [-1.0, -0.75, -0.5, 0.75].iter().enumerate() {
                assert!((x[index] - expected).abs() < 1e-6, "{x:?}");
            }
        }
        other => panic!("expected a quaternion track, got {other:?}"),
    }
}

#[test]
fn a_wrong_frame_bit_count_is_rejected() {
    let system = simple_fixture(
        BlockSpec {
            frames: 2,
            class4: vec![(0, 3, 0.25, 0.0, vec![0, 1])],
            frame_bits: Some(4),
            ..BlockSpec::default()
        },
        2,
        0.1,
    );
    let dictionary = read_dictionary(&system).unwrap();
    let error = read_animation(&system, dictionary.animations[0].at, 0).unwrap_err();
    assert!(
        matches!(error, Issue::Malformed { field, .. } if field == "class 4 bit budget"),
        "{error}"
    );
}

#[test]
fn a_class_four_sample_reads_the_whole_32_bit_word() {
    let system = simple_fixture(
        BlockSpec {
            frames: 1,
            class4: vec![(0, 32, 1.0, 0.0, vec![u32::MAX])],
            ..BlockSpec::default()
        },
        1,
        0.1,
    );
    let dictionary = read_dictionary(&system).unwrap();
    let animation = read_animation(&system, dictionary.animations[0].at, 0).unwrap();
    assert!(animation.blocks[0].encodings.contains(&4));
    let TrackValues::Quaternion(values) = &animation.samples[0] else {
        panic!("expected a quaternion sample");
    };
    assert_eq!(values[0][0], u32::MAX as f32);
}

#[test]
fn the_bit_reader_has_no_width_above_32() {
    let bits = Bits { bytes: &[0xFF; 16] };
    assert_eq!(bits.read(0, 32), Some(u32::MAX));
    assert_eq!(bits.read(0, 33), None);
}

#[test]
fn indexed_values_come_from_the_table() {
    let system = simple_fixture(
        BlockSpec {
            frames: 3,
            class5: vec![(0, 2, 4, vec![0, 5, 10, 15], 0.5, 1.0, vec![0, 3, 1])],
            ..BlockSpec::default()
        },
        3,
        0.2,
    );
    let dictionary = read_dictionary(&system).unwrap();
    let animation = read_animation(&system, dictionary.animations[0].at, 0).unwrap();
    match &animation.samples[0] {
        TrackValues::Quaternion(values) => {
            let x: Vec<f32> = values.iter().map(|value| value[0]).collect();
            assert!((x[0] - 1.0).abs() < 1e-6, "{x:?}");
            assert!((x[1] - 8.5).abs() < 1e-6, "{x:?}");
            assert!((x[2] - 3.5).abs() < 1e-6, "{x:?}");
        }
        other => panic!("expected a quaternion track, got {other:?}"),
    }
}

#[test]
fn the_omitted_quaternion_component_is_the_positive_root() {
    let system = simple_fixture(
        BlockSpec {
            frames: 1,
            class0: vec![(0, [0.0, 0.6, 0.0])],
            class7: vec![1],
            class1: vec![(4, [0.0, 0.0, 0.0])],
            ..BlockSpec::default()
        },
        1,
        0.1,
    );
    let dictionary = read_dictionary(&system).unwrap();
    let animation = read_animation(&system, dictionary.animations[0].at, 0).unwrap();
    match &animation.samples[0] {
        TrackValues::Quaternion(values) => {
            let value = values[0];
            // Stored (0.0, 0.6, 0.0) with the component at index 1 omitted.
            assert!((value[1] - 0.8).abs() < 1e-6, "{value:?}");
            let norm = (value[0] * value[0]
                + value[1] * value[1]
                + value[2] * value[2]
                + value[3] * value[3])
                .sqrt();
            assert!((norm - 1.0).abs() < 1e-6);
        }
        other => panic!("expected a quaternion track, got {other:?}"),
    }
}

#[test]
fn stored_four_component_quaternions_are_normalised() {
    let system = simple_fixture(
        BlockSpec {
            frames: 1,
            class8: vec![0],
            class1: vec![(4, [0.0, 0.0, 0.0])],
            ..BlockSpec::default()
        },
        1,
        0.1,
    );
    // Class 8 targets slot 0 and normalises the four stored values, which the
    // fixture leaves at zero; the decoder must reject the degenerate quaternion
    // rather than fabricate an orientation.
    let dictionary = read_dictionary(&system).unwrap();
    let error = read_animation(&system, dictionary.animations[0].at, 0).unwrap_err();
    assert!(
        matches!(error, Issue::Malformed { field, .. } if field == "class 8 quaternion"),
        "{error}"
    );
}

#[test]
fn an_unsupported_descriptor_extent_rejects_the_block() {
    let system = simple_fixture(
        BlockSpec {
            frames: 1,
            class1: vec![(4, [0.0, 0.0, 0.0])],
            class8: vec![8],
            bad_descriptors: Some(4),
            ..BlockSpec::default()
        },
        1,
        0.1,
    );
    let dictionary = read_dictionary(&system).unwrap();
    let error = read_animation(&system, dictionary.animations[0].at, 0).unwrap_err();
    assert!(matches!(error, Issue::Malformed { .. }), "{error}");
}

/// Builds a single-superblock class-10 channel from integer samples.
fn class10_channel(samples: &[i32], quantum: f32, offset: f32) -> Vec<u8> {
    let mut deltas = Vec::new();
    // Second difference per frame: d[0] is unused by the decoder.
    let mut velocity = 0i32;
    let mut previous = samples[0];
    for &value in &samples[1..] {
        let next_velocity = value - previous;
        deltas.push(next_velocity - velocity);
        velocity = next_velocity;
        previous = value;
    }
    let width = deltas
        .iter()
        .map(|&value| bit_count(zigzag_encode(value)))
        .max()
        .unwrap_or(0);
    let anchor = samples[0];
    let anchor_bits = bit_count(anchor as u32).max(1);
    let mut prefix = Vec::new();
    let mut bit = 0usize;
    push_bits(&mut prefix, &mut bit, anchor as u32, anchor_bits);
    for _ in 0..width {
        push_bits(&mut prefix, &mut bit, 0, 1);
    }
    push_bits(&mut prefix, &mut bit, 1, 1);
    prefix.resize(prefix.len().div_ceil(4) * 4, 0);

    // Eight lanes hold the eight delta values of the single group.
    let mut lanes = vec![vec![0u8; 4]; 8];
    for (index, &delta) in deltas.iter().enumerate() {
        let value = zigzag_encode(delta);
        let mut lane_bit = 0usize;
        push_bits(&mut lanes[index], &mut lane_bit, value, width);
    }
    let mut words = Vec::new();
    for lane in &lanes {
        words.extend_from_slice(lane);
    }
    let dwords = 4 + prefix.len() / 4 + words.len() / 4;
    let mut raw = Vec::new();
    raw.extend_from_slice(&(dwords as u32).to_le_bytes());
    raw.push(0); // offset bits
    raw.push(anchor_bits as u8);
    raw.push(1); // lane dwords
    raw.push(0);
    raw.extend_from_slice(&quantum.to_le_bytes());
    raw.extend_from_slice(&offset.to_le_bytes());
    raw.extend_from_slice(&prefix);
    raw.extend_from_slice(&words);
    raw
}

fn zigzag_encode(value: i32) -> u32 {
    ((value << 1) ^ (value >> 31)) as u32
}

#[test]
fn class_10_rebuilds_an_integer_curve() {
    let samples = [3i32, 5, 6, 6, 5, 3, 0, -3, -6];
    let raw = class10_channel(&samples, 0.5, 10.0);
    let system = simple_fixture(
        BlockSpec {
            frames: samples.len() as u16,
            class10: vec![(0, raw)],
            ..BlockSpec::default()
        },
        samples.len() as u16,
        0.8,
    );
    let dictionary = read_dictionary(&system).unwrap();
    let animation = read_animation(&system, dictionary.animations[0].at, 0).unwrap();
    match &animation.samples[0] {
        TrackValues::Quaternion(values) => {
            for (index, expected) in samples.iter().enumerate() {
                let value = 10.0 + *expected as f32 * 0.5;
                assert!(
                    (values[index][0] - value).abs() < 1e-5,
                    "{index}: {values:?}"
                );
            }
        }
        other => panic!("expected a quaternion track, got {other:?}"),
    }
}

#[test]
fn a_class_10_anchor_that_disagrees_is_rejected() {
    let samples = [0i32, 4, 8, 12, 16, 20, 24, 28, 32];
    let mut raw = class10_channel(&samples, 1.0, 0.0);
    // The anchor lives in the first prefix bits after the 16-byte header.
    raw[17] ^= 0x01;
    let system = simple_fixture(
        BlockSpec {
            frames: samples.len() as u16,
            class10: vec![(0, raw)],
            ..BlockSpec::default()
        },
        samples.len() as u16,
        0.8,
    );
    let dictionary = read_dictionary(&system).unwrap();
    let error = read_animation(&system, dictionary.animations[0].at, 0).unwrap_err();
    assert!(matches!(error, Issue::Malformed { .. }), "{error}");
}

#[test]
fn a_truncated_block_is_reported() {
    let mut system = simple_fixture(
        BlockSpec {
            frames: 2,
            class0: vec![(0, [0.0, 0.0, 0.0])],
            class1: vec![(4, [0.0, 0.0, 0.0])],
            ..BlockSpec::default()
        },
        2,
        0.1,
    );
    let dictionary = read_dictionary(&system).unwrap();
    let animation = read_animation(&system, dictionary.animations[0].at, 0).unwrap();
    let block_at = animation.blocks[0].at as usize;
    system.truncate(block_at + 0x10);
    let error = read_animation(&system, dictionary.animations[0].at, 0).unwrap_err();
    assert!(
        matches!(error, Issue::Bounds { .. } | Issue::Pointer { .. }),
        "{error}"
    );
}

#[test]
fn a_motion_clip_is_enumerated_but_not_sampled() {
    let mut system = simple_fixture(
        BlockSpec {
            frames: 1,
            class0: vec![(0, [0.0, 0.0, 0.0])],
            class1: vec![(4, [0.0, 0.0, 0.0])],
            ..BlockSpec::default()
        },
        1,
        0.1,
    );
    let dictionary = read_dictionary(&system).unwrap();
    let clip_at = dictionary.clips[0].at as usize;
    let motion_name_at = system.len();
    system.extend_from_slice(b"pack:/test.motion\0");
    system[clip_at + 0x28..clip_at + 0x30].copy_from_slice(&0x6000_0000u64.to_le_bytes());
    system[clip_at + 0x30..clip_at + 0x38]
        .copy_from_slice(&(SYSTEM_BASE | motion_name_at as u64).to_le_bytes());
    let dictionary = read_dictionary(&system).unwrap();
    assert_eq!(dictionary.clips[0].form, ClipForm::Motion);
    assert_eq!(
        dictionary.clips[0].name.as_deref(),
        Some("pack:/test.motion")
    );
    assert!(!dictionary.clips[0].sampling_eligible());
}

#[test]
fn a_missing_clip_map_is_reported() {
    let mut system = simple_fixture(
        BlockSpec {
            frames: 1,
            class0: vec![(0, [0.0, 0.0, 0.0])],
            class1: vec![(4, [0.0, 0.0, 0.0])],
            ..BlockSpec::default()
        },
        1,
        0.1,
    );
    system[0x48..0x50].fill(0);
    let dictionary = read_dictionary(&system).unwrap();
    assert!(!dictionary.complete);
    assert!(dictionary.clips.is_empty());
}

#[test]
fn an_uninterpreted_value_type_is_preserved() {
    let system = fixture(
        ClipSpec {
            name: "pack:/test_clip.clip",
            duration: 0.1,
            animation_key: 1,
            start: 0.0,
            end: 0.1,
            rate: 1.0,
        },
        AnimationSpec {
            key: 1,
            name: "pack:/test.anim",
            frames: 1,
            duration: 0.1,
            tracks: vec![Track {
                target: 0x1111_2222,
                channel_key: 0xDEAD_BEEF,
                channel: Channel::Other(0xDEAD_BEEF),
                value: ValueType::Other(9),
            }],
            blocks: vec![BlockSpec {
                frames: 1,
                ..BlockSpec::default()
            }],
        },
    );
    let dictionary = read_dictionary(&system).unwrap();
    let animation = read_animation(&system, dictionary.animations[0].at, 0).unwrap();
    assert_eq!(animation.tracks[0].channel, Channel::Other(0xDEAD_BEEF));
    assert_eq!(
        animation.samples[0],
        TrackValues::Undecoded { value_type: 9 }
    );
}

#[test]
fn two_blocks_stitch_after_dropping_the_repeated_first_sample() {
    // Both blocks write slot 0, so the sample order shows the stitch: 0, 1, 2
    // from block 0, then 1 and 2 from block 1. Its first sample, 3, repeats the
    // frame block 0 already ended on and must not appear.
    let system = two_block_fixture(5);
    let dictionary = read_dictionary(&system).unwrap();
    let animation = read_animation(&system, dictionary.animations[0].at, 0).unwrap();
    assert_eq!(animation.blocks.len(), 2);
    assert_eq!(animation.frame_count, 5);
    assert!(animation.timing_consistent, "{:?}", animation.issues);
    let TrackValues::Quaternion(values) = &animation.samples[0] else {
        panic!("expected a quaternion track");
    };
    assert_eq!(values.len(), 5);
    let x: Vec<f32> = values.iter().map(|value| value[0]).collect();
    for (index, expected) in [0.0f32, 0.25, 0.5, 0.25, 0.5].iter().enumerate() {
        assert!((x[index] - expected).abs() < 1e-6, "{x:?}");
    }
}

#[test]
fn a_block_frame_sum_that_disagrees_with_the_header_is_reported() {
    // The same two blocks stitch to five samples, so a header that claims six
    // frames is inconsistent.
    let system = two_block_fixture(6);
    let dictionary = read_dictionary(&system).unwrap();
    let animation = read_animation(&system, dictionary.animations[0].at, 0).unwrap();
    assert!(!animation.timing_consistent);
    assert!(
        matches!(
            animation.issues.as_slice(),
            [Issue::Malformed { field, .. }] if *field == "animation timing"
        ),
        "{:?}",
        animation.issues
    );
}

fn two_block_fixture(frames: u16) -> Vec<u8> {
    fixture(
        ClipSpec {
            name: "pack:/test_clip.clip",
            duration: 0.4,
            animation_key: 0xAAAA_0001,
            start: 0.0,
            end: 0.4,
            rate: 1.0,
        },
        AnimationSpec {
            key: 0xAAAA_0001,
            name: "pack:/test.anim",
            frames,
            duration: 0.4,
            tracks: vec![rotation_track(0x6686_685C)],
            blocks: vec![
                BlockSpec {
                    frames: 3,
                    class4: vec![(0, 2, 0.25, 0.0, vec![0, 1, 2])],
                    ..BlockSpec::default()
                },
                BlockSpec {
                    frames: 3,
                    class4: vec![(0, 2, 0.25, 0.0, vec![3, 1, 2])],
                    ..BlockSpec::default()
                },
            ],
        },
    )
}

#[test]
fn a_map_walk_crosses_the_former_node_and_entry_caps() {
    const COUNT: usize = (1 << 16) + 1;
    let mut state = Builder::new(0x80);
    let buckets = state.alloc(8, 8);
    let nodes: Vec<usize> = (0..COUNT).map(|_| state.alloc(NODE_LEN, 8)).collect();
    state.pointer(buckets, nodes[0]);
    for (index, &node) in nodes.iter().enumerate() {
        state.u32(node, index as u32);
        state.pointer(node + 8, node);
        if let Some(&next) = nodes.get(index + 1) {
            state.pointer(node + 16, next);
        }
    }
    let system = state.finish();
    let entries = walk_map(&system, buckets as u32, 1, "test map").unwrap();
    assert_eq!(entries.len(), COUNT);
    assert_eq!(entries[COUNT - 1].0, (COUNT - 1) as u32);
}

#[test]
fn a_dictionary_crosses_the_former_bucket_and_dictionary_caps() {
    const BUCKETS: usize = (1 << 16) + 1;
    const DICTIONARIES: usize = (1 << 10) + 1;
    let mut state = Builder::new(0x80);
    let buckets = state.alloc(BUCKETS * 8, 8);
    let array = state.alloc(DICTIONARIES * ANIMATION_DICTIONARY_LEN, 8);
    state.pointer(0x48, buckets);
    state.u32(0x50, BUCKETS as u32);
    state.u32(0x58, 0);
    state.pointer(0x70, array);
    state.u16(0x78, DICTIONARIES as u16);
    let system = state.finish();
    let dictionary = read_dictionary(&system).unwrap();
    assert!(dictionary.clips.is_empty());
    assert_eq!(dictionary.animation_dictionaries.len(), DICTIONARIES);
    assert!(dictionary.complete, "{:?}", dictionary.issues);
}

#[test]
fn an_aggregate_block_value_set_crosses_the_former_cap() {
    // 2,048 tracks over 1,024 one-frame blocks hold 8.4 million live values,
    // more than the former 4,194,304 value cap, and still stitch to one sample.
    let tracks: Vec<Track> = (0..2048).map(|_| rotation_track(0x6686_685C)).collect();
    let blocks: Vec<BlockSpec> = (0..1024)
        .map(|_| BlockSpec {
            frames: 1,
            ..BlockSpec::default()
        })
        .collect();
    let system = fixture(
        ClipSpec {
            name: "pack:/test_clip.clip",
            duration: 1.0,
            animation_key: 0xAAAA_0001,
            start: 0.0,
            end: 1.0,
            rate: 1.0,
        },
        AnimationSpec {
            key: 0xAAAA_0001,
            name: "pack:/test.anim",
            frames: 1,
            duration: 1.0,
            tracks,
            blocks,
        },
    );
    let dictionary = read_dictionary(&system).unwrap();
    let animation = read_animation(&system, dictionary.animations[0].at, 0).unwrap();
    assert_eq!(animation.blocks.len(), 1024);
    assert_eq!(animation.tracks.len(), 2048);
    assert!(animation.timing_consistent, "{:?}", animation.issues);
    assert_eq!(animation.samples.len(), 2048);
}

/// Reads a decoded clip dictionary named by `LF_TEST_ANIMATION` and checks the
/// checks the decoder applies to it. Ignored by default because it needs a
/// caller-supplied game resource.
#[test]
#[ignore = "requires LF_TEST_ANIMATION, a decoded clip dictionary"]
fn a_real_clip_dictionary_decodes() {
    let path = std::env::var("LF_TEST_ANIMATION").expect("LF_TEST_ANIMATION");
    let bytes = std::fs::read(&path).expect("the clip dictionary");
    let map = crate::resource::page_map_offset(&bytes).expect("a resource head") as usize;
    let graphics_pages = bytes[map + 9];
    let system = if graphics_pages == 0 {
        &bytes[..]
    } else {
        let split: usize = std::env::var("LF_TEST_ANIMATION_SYSTEM")
            .expect("LF_TEST_ANIMATION_SYSTEM")
            .parse()
            .expect("a byte count");
        &bytes[..split]
    };
    let dictionary = read_dictionary(system).expect("a decoded dictionary");
    assert!(dictionary.complete, "{:?}", dictionary.issues);
    assert!(!dictionary.clips.is_empty());
    let clip = dictionary
        .clips
        .iter()
        .find(|clip| clip.sampling_eligible())
        .expect("a sampling-eligible clip");
    for binding in &clip.bindings {
        if let Some(duration) = clip.duration {
            assert!(
                (binding.duration() - duration).abs() <= duration.abs().max(1.0) * 1e-3,
                "binding {} gives {} against {duration}",
                binding.animation_key,
                binding.duration()
            );
        }
    }
    let animation_ref = dictionary
        .animations
        .iter()
        .find(|animation| Some(animation.at) == clip.bindings.iter().find_map(|b| b.animation))
        .expect("the bound animation");
    let animation =
        read_animation(system, animation_ref.at, animation_ref.key).expect("a decoded animation");
    assert!(animation.timing_consistent);
    assert!(animation.frame_count > 1);
    assert!(animation.sample_interval().is_some());
    assert!(
        animation
            .blocks
            .iter()
            .any(|block| !block.encodings.is_empty()),
        "the block used no recognised encoding"
    );
    let mut rotations = 0usize;
    let mut nonconstant = 0usize;
    for (index, track) in animation.tracks.iter().enumerate() {
        if track.channel != Channel::BoneRotation {
            continue;
        }
        rotations += 1;
        let TrackValues::Quaternion(values) = &animation.samples[index] else {
            continue;
        };
        let mut differs = false;
        for value in values {
            let length = (value[0] * value[0]
                + value[1] * value[1]
                + value[2] * value[2]
                + value[3] * value[3])
                .sqrt();
            assert!((length - 1.0).abs() < 1e-4, "track {index} length {length}");
            if (value[0] - values[0][0]).abs() > 1e-5
                || (value[1] - values[0][1]).abs() > 1e-5
                || (value[2] - values[0][2]).abs() > 1e-5
                || (value[3] - values[0][3]).abs() > 1e-5
            {
                differs = true;
            }
        }
        if differs {
            nonconstant += 1;
        }
    }
    assert!(rotations > 0);
    assert!(nonconstant > 0, "every rotation track was constant");
    eprintln!(
        "{}: {} clip(s), {} animation(s), {rotations} rotation track(s), {nonconstant} nonconstant, encodings {:?}",
        dictionary.name.as_deref().unwrap_or("unnamed"),
        dictionary.clips.len(),
        dictionary.animations.len(),
        animation
            .blocks
            .iter()
            .flat_map(|block| block.encodings.iter().copied())
            .collect::<std::collections::BTreeSet<_>>()
    );
}

#[test]
fn malformed_input_never_panics() {
    crate::malformed::sweep("clip", &three_frames(), |bytes| {
        let Ok(dictionary) = read_dictionary(bytes) else {
            return false;
        };
        let animations = dictionary.animations.iter().all(|animation| {
            read_animation(bytes, animation.at, animation.key)
                .is_ok_and(|animation| animation.issues.is_empty())
        });
        dictionary.complete && animations
    });
}
