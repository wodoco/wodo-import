use super::*;
use proptest::prelude::*;
use std::collections::HashMap;
use std::sync::Arc;
use yrs::types::Attrs;
use yrs::updates::decoder::Decode;
use yrs::updates::encoder::Encode;
use yrs::{
    Any, Array, ArrayPrelim, Doc, GetString, Map, MapPrelim, ReadTxn, StateVector, Text,
    TextPrelim, Transact, Update, Xml, XmlElementPrelim, XmlFragment, XmlTextPrelim,
};

fn var(mut number: u64, out: &mut Vec<u8>) {
    while number >= 128 {
        out.push(number as u8 | 128);
        number >>= 7;
    }
    out.push(number as u8);
}

fn bytes(parts: &[&[u8]], number: u64, rest: &[u8]) -> Vec<u8> {
    let mut out = parts.concat();
    var(number, &mut out);
    out.extend(rest);
    out
}

fn reason(result: Result<(), Error>) -> String {
    result.unwrap_err().to_string()
}

/// One block for client 1 at clock 0, under the root type `a`
const ONE_ANY_BLOCK: &[u8] = &[1, 1, 1, 0, ANY, 1, 1, b'a', 1];

fn nested_arrays(depth: usize) -> Vec<u8> {
    let mut update = ONE_ANY_BLOCK.to_vec();
    update.extend([117, 1].repeat(depth));
    update.extend([126, 0]);
    update
}

#[test]
fn elements_are_blocks_and_values() {
    // One block holding arrays 1, 2 and 3 deep, and the null inside them
    assert_eq!(count_elements(&nested_arrays(3)).unwrap(), 5);
    // A JSON block reads one string more than its length says
    let json = [1, 1, 1, 0, JSON, 1, 1, b'a', 1, 1, b'1', 1, b'2', 0];
    assert_eq!(count_elements(&json).unwrap(), 3);
}

#[test]
fn counts_beyond_the_message_are_refused() {
    for claimed in [5, u32::MAX as u64, 1 << 36, u64::MAX] {
        let cases = [
            check_state_vector(&bytes(&[], claimed, &[1, 1])),
            // Clients, blocks, values, deleting clients, deleted ranges
            check_update(&bytes(&[], claimed, &[1, 1])),
            check_update(&bytes(&[&[1]], claimed, &[1, 1])),
            check_update(&bytes(&[&ONE_ANY_BLOCK[..8]], claimed, &[126, 0])),
            check_update(&bytes(&[&[0]], claimed, &[1, 1])),
            check_update(&bytes(&[&[0, 1, 1]], claimed, &[1, 1])),
        ];
        for case in cases {
            assert!(reason(case).contains("count exceeds"), "{claimed}");
        }
    }
}

#[test]
fn nesting_is_limited_to_what_yrs_decodes_on_a_small_stack() {
    let deepest = nested_arrays(MAX_VALUE_DEPTH);
    check_update(&deepest).unwrap();
    std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(move || Update::decode_v1(&deepest).map(drop).unwrap())
        .unwrap()
        .join()
        .unwrap();

    for depth in [MAX_VALUE_DEPTH + 1, 200_000] {
        let result = check_update(&nested_arrays(depth));
        assert!(reason(result).contains("nests too deep"));
    }
}

#[test]
fn clocks_that_overflow_are_refused() {
    let max = u32::MAX as u64;
    let skip = bytes(&[&[1, 1, 1, 1, SKIP]], max, &[0]);
    let collected = bytes(&[&[1, 1, 1, 1, GC]], max, &[0]);
    let deleted = bytes(&[&[0, 1, 1, 1, 1]], max, &[]);
    for update in [skip, collected, deleted] {
        assert!(reason(check_update(&update)).contains("clock overflows"));
    }
}

#[test]
fn malformed_content_is_refused() {
    let empty_range = check_update(&[1, 1, 1, 0, GC, 0, 0]);
    assert!(reason(empty_range).contains("is empty"));

    let not_utf8 = check_update(&[1, 1, 1, 0, STRING, 1, 1, b'a', 1, 0xff, 0]);
    assert!(reason(not_utf8).contains("not UTF-8"));

    let unknown_tag = check_update(&[1, 1, 1, 0, 12, 1, 1, b'a', 0]);
    assert!(matches!(unknown_tag, Err(Error::UnexpectedValue)));
}

/// An edit of a document that uses every kind of content we store
#[derive(Debug, Clone)]
enum Edit {
    Text(String),
    Format(u32),
    DeleteText(u32),
    Set(u8, Any),
    SetNested(u8, Any),
    Remove(u8),
    Push(Any),
    Xml(String),
    Subdoc(u8),
    Move(u32, u32),
}

fn any() -> impl Strategy<Value = Any> {
    let leaf = prop_oneof![
        Just(Any::Null),
        Just(Any::Undefined),
        proptest::bool::ANY.prop_map(Any::Bool),
        (-1.0e9..1.0e9).prop_map(Any::Number),
        (-1_000_000_i32..1_000_000).prop_map(|n| Any::Number(n as f64)),
        proptest::num::i64::ANY.prop_map(Any::BigInt),
        "\\PC{0,12}".prop_map(|s| Any::String(s.into())),
        proptest::collection::vec(0u8.., 0..12).prop_map(|b| Any::Buffer(b.into())),
    ];
    leaf.prop_recursive(4, 24, 4, |inner| {
        prop_oneof![
            proptest::collection::vec(inner.clone(), 0..4).prop_map(|v| Any::Array(v.into())),
            proptest::collection::hash_map("\\PC{0,6}", inner, 0..4)
                .prop_map(|m| Any::Map(Arc::new(m))),
        ]
    })
}

fn edit() -> impl Strategy<Value = Edit> {
    prop_oneof![
        "\\PC{1,12}".prop_map(Edit::Text),
        (0u32..20).prop_map(Edit::Format),
        (0u32..20).prop_map(Edit::DeleteText),
        (0u8..4, any()).prop_map(|(k, v)| Edit::Set(k, v)),
        (0u8..4, any()).prop_map(|(k, v)| Edit::SetNested(k, v)),
        (0u8..4).prop_map(Edit::Remove),
        any().prop_map(Edit::Push),
        "\\PC{0,12}".prop_map(Edit::Xml),
        (0u8..4).prop_map(Edit::Subdoc),
        (0u32..8, 0u32..8).prop_map(|(from, to)| Edit::Move(from, to)),
    ]
}

/// The update of every edit, then the whole state
fn updates_of(edits: &[Edit]) -> Vec<Vec<u8>> {
    let doc = Doc::new();
    let text = doc.get_or_insert_text("text");
    let map = doc.get_or_insert_map("map");
    let array = doc.get_or_insert_array("array");
    let xml = doc.get_or_insert_xml_fragment("xml");
    let mut updates = Vec::new();
    for edit in edits {
        let mut txn = doc.transact_mut();
        match edit {
            Edit::Text(s) => text.push(&mut txn, s),
            Edit::Format(at) if *at < text.len(&txn) && text.get_string(&txn).is_ascii() => {
                let bold: Attrs = HashMap::from([("bold".into(), Any::Bool(true))]);
                text.format(&mut txn, *at, 1, bold);
            }
            Edit::DeleteText(at) if *at < text.len(&txn) && text.get_string(&txn).is_ascii() => {
                text.remove_range(&mut txn, *at, 1)
            }
            Edit::Format(_) | Edit::DeleteText(_) => {}
            Edit::Set(key, value) => {
                map.insert(&mut txn, key.to_string(), value.clone());
            }
            Edit::SetNested(key, value) => {
                let nested = MapPrelim::from([("value".to_string(), value.clone())]);
                map.insert(&mut txn, key.to_string(), nested);
            }
            Edit::Remove(key) => {
                map.remove(&mut txn, &key.to_string());
            }
            Edit::Push(value) => {
                array.push_back(&mut txn, value.clone());
                array.push_back(&mut txn, ArrayPrelim::from([value.clone()]));
                array.push_back(&mut txn, TextPrelim::new("text"));
            }
            Edit::Xml(s) => {
                let element = xml.push_back(&mut txn, XmlElementPrelim::empty("paragraph"));
                element.insert_attribute(&mut txn, "id", s.as_str());
                element.push_back(&mut txn, XmlTextPrelim::new(s.as_str()));
            }
            Edit::Subdoc(key) => {
                map.insert(&mut txn, key.to_string(), Doc::new());
            }
            Edit::Move(from, to) => {
                let len = array.len(&txn);
                if *from < len && *to <= len {
                    array.move_to(&mut txn, *from, *to);
                }
            }
        }
        updates.push(txn.encode_update_v1());
    }
    updates.push(
        doc.transact()
            .encode_state_as_update_v1(&StateVector::default()),
    );
    updates
}

proptest! {
    #[test]
    fn whatever_yrs_encodes_passes(edits in proptest::collection::vec(edit(), 1..24)) {
        for update in updates_of(&edits) {
            prop_assert!(check_update(&update).is_ok(), "{:?}", check_update(&update));
            let state_vector = Update::decode_v1(&update).unwrap().state_vector().encode_v1();
            prop_assert!(check_state_vector(&state_vector).is_ok());
        }
    }

    /// What passes after corruption decodes without a panic, and what yrs
    /// decodes is refused only for a reason of ours.
    #[test]
    fn corrupted_updates_never_panic_yrs(
        edits in proptest::collection::vec(edit(), 1..12),
        corruptions in proptest::collection::vec((0usize..4096, 0u8..), 1..4),
    ) {
        let mut update = updates_of(&edits).pop().unwrap();
        for (at, byte) in corruptions {
            let at = at % update.len();
            update[at] = byte;
        }
        match check_update(&update) {
            Ok(()) => drop(Update::decode_v1(&update)),
            Err(Error::Custom(_)) => {}
            Err(_) => prop_assert!(Update::decode_v1(&update).is_err()),
        }
    }
}
