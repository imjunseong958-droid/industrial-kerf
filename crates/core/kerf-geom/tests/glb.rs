//! `kerf_geom::glb`: what any bytes give, a `.glb` written and read back, and the files and
//! accessors that do not read, each refused with why and none read by a length it does not
//! have.

use kerf_geom::glb::json::{Document, Named};
use kerf_geom::glb::{self, Component, Elements, Error, Glb};
use proptest::prelude::*;
use serde_json::json;

/// A `.glb` of `json` and `bin` as written by hand, with lengths as given.
fn by_hand(
    total: u32,
    json_kind: &[u8; 4],
    json: &[u8],
    chunks: &[(u32, &[u8; 4], &[u8])],
) -> Vec<u8> {
    let mut bytes = b"glTF".to_vec();
    bytes.extend(2u32.to_le_bytes());
    bytes.extend(total.to_le_bytes());
    bytes.extend((json.len() as u32).to_le_bytes());
    bytes.extend(json_kind);
    bytes.extend(json);
    for (length, kind, chunk) in chunks {
        bytes.extend(length.to_le_bytes());
        bytes.extend(*kind);
        bytes.extend(*chunk);
    }
    bytes
}

#[test]
fn a_file_that_is_no_whole_glb_is_refused_and_says_why() {
    let json = br#"{"asset":{"version":"2.0"}}"#;
    let whole = glb::write(json, &[1, 2, 3, 4]);
    let with = |change: &dyn Fn(&mut Vec<u8>)| {
        let mut bytes = whole.clone();
        change(&mut bytes);
        bytes
    };
    let end = whole.len() as u32;
    let cases: Vec<(&str, Vec<u8>, Error)> = vec![
        ("nothing", Vec::new(), Error::TooShort { length: 0 }),
        (
            "a header cut short",
            whole[..10].to_vec(),
            Error::TooShort { length: 10 },
        ),
        (
            "another file's first bytes",
            with(&|bytes| bytes[..4].copy_from_slice(b"PK\x03\x04")),
            Error::NotGlb,
        ),
        (
            "version 1",
            with(&|bytes| bytes[4..8].copy_from_slice(&1u32.to_le_bytes())),
            Error::Version(1),
        ),
        (
            "a length past its end",
            with(&|bytes| bytes[8..12].copy_from_slice(&(end + 1).to_le_bytes())),
            Error::CutShort {
                said: u64::from(end) + 1,
                has: u64::from(end),
            },
        ),
        (
            "its buffer first",
            with(&|bytes| bytes[16..20].copy_from_slice(b"BIN\0")),
            Error::FirstNotJson,
        ),
        (
            "a JSON chunk past its end",
            with(&|bytes| bytes[12..16].copy_from_slice(&u32::MAX.to_le_bytes())),
            Error::JsonPastEnd {
                chunk: u32::MAX,
                total: u64::from(end),
            },
        ),
        (
            "a buffer chunk past its end",
            by_hand(
                60,
                b"JSON",
                &[json.as_slice(), b" "].concat(),
                &[(u32::MAX, b"BIN\0", &[0; 4])],
            ),
            Error::ChunkPastEnd {
                at: 48,
                chunk: u32::MAX,
                total: 60,
            },
        ),
    ];
    for (what, bytes, why) in cases {
        assert_eq!(Glb::parse(&bytes), Err(why), "{what}");
    }
}

#[test]
fn a_glb_gives_its_json_its_first_buffer_and_nothing_past_its_length() {
    let json = br#"{"a":1}"#;
    // An unknown chunk between, a second buffer after, and bytes past the length it says.
    let mut bytes = by_hand(
        12 + 8 + 8 + 8 + 4 + 8 + 4 + 8 + 4,
        b"JSON",
        &[json.as_slice(), b" "].concat(),
        &[
            (4, b"XTRA", &[9; 4]),
            (4, b"BIN\0", &[1, 2, 3, 4]),
            (4, b"BIN\0", &[5, 6, 7, 8]),
        ],
    );
    bytes.extend([0xFF; 7]);
    let read = Glb::parse(&bytes).expect("a .glb");
    assert_eq!(read.json, b"{\"a\":1} ");
    assert_eq!(read.bin, Some(&[1u8, 2, 3, 4][..]));
    // And with none, it has none.
    let none = glb::write(json, &[]);
    assert_eq!(Glb::parse(&none).unwrap().bin, None);
}

/// A file's buffers, in order.
type Buffers<'a> = &'a [&'a [u8]];

/// A file of one buffer of `bin` with `accessors` onto `views` of it.
fn document(views: serde_json::Value, accessors: serde_json::Value) -> Document {
    Document::of(&json!({
        "buffers": [{"byteLength": 64}],
        "bufferViews": views,
        "accessors": accessors,
    }))
}

#[test]
fn an_accessor_that_does_not_read_is_refused_and_says_why() {
    let bin = [0u8; 64];
    let view = json!([{"buffer": 0, "byteOffset": 0, "byteLength": 48}]);
    let floats = |more: serde_json::Value| {
        let mut accessor =
            json!({"bufferView": 0, "componentType": 5126, "count": 4, "type": "VEC3"});
        for (key, value) in more.as_object().unwrap() {
            accessor[key] = value.clone();
        }
        json!([accessor])
    };
    let (one, empty, none): (Buffers, Buffers, Buffers) = (&[&bin], &[&[]], &[]);
    let cases: Vec<(&str, Document, Buffers, Named, Error)> = vec![
        (
            "not named by a number",
            document(view.clone(), floats(json!({}))),
            one,
            Named(None),
            Error::NoAccessor,
        ),
        (
            "not in the file",
            document(view.clone(), floats(json!({}))),
            one,
            Named(Some(1)),
            Error::NoAccessor,
        ),
        (
            "one element past its view",
            document(view.clone(), floats(json!({"count": 5}))),
            one,
            Named(Some(0)),
            Error::PastView,
        ),
        (
            "past its view by its offset",
            document(view.clone(), floats(json!({"byteOffset": 4}))),
            one,
            Named(Some(0)),
            Error::PastView,
        ),
        (
            "an offset past its view",
            document(view.clone(), floats(json!({"byteOffset": 1_000_000}))),
            one,
            Named(Some(0)),
            Error::PastView,
        ),
        (
            "so many that count times stride overflows",
            document(view.clone(), floats(json!({"count": u64::MAX}))),
            one,
            Named(Some(0)),
            Error::PastView,
        ),
        (
            "a stride that overflows",
            document(
                json!([{"buffer": 0, "byteLength": 48, "byteStride": u64::MAX}]),
                floats(json!({"count": 2})),
            ),
            one,
            Named(Some(0)),
            Error::PastView,
        ),
        (
            "a view past its buffer",
            document(
                json!([{"buffer": 0, "byteOffset": 32, "byteLength": 48}]),
                floats(json!({})),
            ),
            one,
            Named(Some(0)),
            Error::ViewPastBuffer,
        ),
        (
            "a view whose end overflows",
            document(
                json!([{"buffer": 0, "byteOffset": u64::MAX, "byteLength": 48}]),
                floats(json!({})),
            ),
            one,
            Named(Some(0)),
            Error::ViewPastBuffer,
        ),
        (
            "a view of a buffer of no bytes",
            document(view.clone(), floats(json!({}))),
            empty,
            Named(Some(0)),
            Error::ViewPastBuffer,
        ),
        (
            "a view of a buffer the file does not have",
            document(view.clone(), floats(json!({}))),
            none,
            Named(Some(0)),
            Error::NoBuffer,
        ),
        (
            "no view",
            document(view.clone(), floats(json!({"bufferView": null}))),
            one,
            Named(Some(0)),
            Error::NoView,
        ),
        (
            "sparse, with indices past its count",
            document(
                view.clone(),
                floats(
                    json!({"sparse": {"count": 1, "indices": {"bufferView": 0, "componentType": 5125}, "values": {"bufferView": 0}}}),
                ),
            ),
            one,
            Named(Some(0)),
            Error::Sparse,
        ),
        (
            "a component of no kind",
            document(view.clone(), floats(json!({"componentType": 5124}))),
            one,
            Named(Some(0)),
            Error::NoComponentType,
        ),
        (
            "a type that is not read",
            document(view.clone(), floats(json!({"type": "MAT3"}))),
            one,
            Named(Some(0)),
            Error::NoShape,
        ),
    ];
    for (what, doc, buffers, accessor, why) in cases {
        assert_eq!(doc.elements(accessor, buffers).err(), Some(why), "{what}");
    }
}

#[test]
fn an_accessor_reads_its_elements_at_their_stride_as_its_kind_says() {
    // Two corners of a position and a normal each, then two shorts read as shares.
    let mut bin = Vec::new();
    for value in [
        1.0f32, 2.0, 3.0, 0.0, 0.0, 1.0, 4.0, 5.0, 6.0, 0.0, 1.0, 0.0,
    ] {
        bin.extend(value.to_le_bytes());
    }
    bin.extend(65535u16.to_le_bytes());
    bin.extend(0u16.to_le_bytes());
    bin.extend((-32767i16).to_le_bytes());
    bin.extend((-32768i16).to_le_bytes());
    let doc = document(
        json!([
            {"buffer": 0, "byteLength": 48, "byteStride": 24},
            {"buffer": 0, "byteOffset": 48, "byteLength": 8},
        ]),
        json!([
            {"bufferView": 0, "componentType": 5126, "count": 2, "type": "VEC3"},
            {"bufferView": 0, "byteOffset": 12, "componentType": 5126, "count": 2, "type": "VEC3"},
            {"bufferView": 1, "componentType": 5123, "count": 2, "type": "SCALAR", "normalized": true},
            {"bufferView": 1, "byteOffset": 4, "componentType": 5122, "count": 2, "type": "SCALAR", "normalized": true},
        ]),
    );
    let buffers = [bin.as_slice()];
    let read = |index: usize, normalize: bool| {
        doc.elements(Named(Some(index)), &buffers)
            .unwrap()
            .numbers(normalize)
    };
    assert_eq!(read(0, false), [1.0, 2.0, 3.0, 4.0, 5.0, 6.0]);
    assert_eq!(read(1, false), [0.0, 0.0, 1.0, 0.0, 1.0, 0.0]);
    assert_eq!(read(2, true), [1.0, 0.0]);
    assert_eq!(read(2, false), [65535.0, 0.0]);
    assert_eq!(read(3, true), [-1.0, -1.0]);
    let shorts = doc.elements(Named(Some(2)), &buffers).unwrap();
    assert!(shorts.normalized() && shorts.component() == Component::U16);
    assert_eq!(
        shorts
            .iter()
            .map(|element| shorts.component().index(element))
            .collect::<Vec<_>>(),
        [Some(65535), Some(0)]
    );
}

proptest! {
    /// Any bytes give a `.glb`'s JSON and buffer within the length its header says, or are
    /// refused: none panic.
    #[test]
    fn any_bytes_read_within_their_length_or_are_refused(
        bytes in proptest::collection::vec(any::<u8>(), 0..96),
        header in proptest::option::of((0u32..120, 0u32..120, 0u32..120)),
    ) {
        let mut bytes = bytes;
        if let Some((total, json, bin)) = header {
            // Most random bytes are refused at the magic: make some of them nearly whole.
            let mut head = b"glTF".to_vec();
            head.extend(2u32.to_le_bytes());
            head.extend(total.to_le_bytes());
            head.extend(json.to_le_bytes());
            head.extend(b"JSON");
            let at = 20 + json as usize;
            if bytes.len() + 20 >= at + 8 {
                let mut rest = bytes.clone();
                rest.splice(json as usize..json as usize, bin.to_le_bytes().into_iter().chain(*b"BIN\0"));
                bytes = rest;
            }
            head.extend(bytes);
            bytes = head;
        }
        if let Ok(read) = Glb::parse(&bytes) {
            let total = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
            let within = |part: &[u8]| {
                let start = part.as_ptr() as usize - bytes.as_ptr() as usize;
                start + part.len() <= total
            };
            prop_assert!(within(read.json));
            prop_assert!(read.bin.is_none_or(within));
        }
    }

    /// A `.glb` written reads back as its JSON and buffer, padded to four bytes.
    #[test]
    fn a_glb_written_reads_back(
        json in proptest::collection::vec(any::<u8>(), 0..40),
        bin in proptest::collection::vec(any::<u8>(), 0..40),
    ) {
        let file = glb::write(&json, &bin);
        prop_assert_eq!(file.len() % 4, 0);
        let read = Glb::parse(&file).unwrap();
        prop_assert_eq!(&read.json[..json.len()], &json[..]);
        prop_assert!(read.json[json.len()..].iter().all(|byte| *byte == b' '));
        prop_assert_eq!(read.json.len(), json.len().next_multiple_of(4));
        match read.bin {
            None => prop_assert!(bin.is_empty()),
            Some(read) => {
                prop_assert_eq!(&read[..bin.len()], &bin[..]);
                prop_assert!(read[bin.len()..].iter().all(|byte| *byte == 0));
            }
        }
    }

    /// Elements are each within their bytes, or refused: never read past them.
    #[test]
    fn elements_lie_within_their_bytes_or_are_refused(
        length in 0usize..64,
        count in prop_oneof![0usize..20, Just(usize::MAX)],
        stride in prop_oneof![0usize..40, Just(usize::MAX)],
        component in prop_oneof![
            Just(Component::I8), Just(Component::U8), Just(Component::I16),
            Just(Component::U16), Just(Component::U32), Just(Component::F32),
        ],
        across in prop_oneof![Just(1usize), Just(2), Just(3), Just(4), Just(16)],
    ) {
        let bytes = vec![7u8; length];
        if let Ok(elements) = Elements::new(&bytes, count, stride, component, across, true) {
            prop_assert_eq!(elements.iter().count(), count);
            prop_assert!(elements.iter().all(|element| element.len() == component.width() * across));
            prop_assert_eq!(elements.numbers(true).len(), count * across);
        }
    }
}
