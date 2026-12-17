//! Checks Yjs bytes that come from outside (a WebSocket client, an uploaded
//! import) before yrs decodes them.
//!
//! yrs trusts its input: it reserves memory for whatever count a message
//! claims, recurses once per nesting level of a value, adds block lengths
//! unchecked and takes strings as UTF-8 unseen. A failed allocation or a stack
//! overflow aborts the process, and with it every document on the node.
//!
//! The checks walk the bytes as yrs's v1 decoder does and allocate nothing.
//! They refuse only what yrs refuses as well or can't handle safely, so
//! anything a Yjs client encodes passes. State loaded from our own storage is
//! not checked.

use yrs::encoding::read::{Cursor, Error, Read};

/// How deep arrays and objects nest in a plain value, as in `serde_json`.
/// Shared types (`Y.Map` in `Y.Map`) are separate blocks and don't count.
const MAX_VALUE_DEPTH: usize = 128;

// Block tags and flags, as in `yrs::block`
const GC: u8 = 0;
const DELETED: u8 = 1;
const JSON: u8 = 2;
const BINARY: u8 = 3;
const STRING: u8 = 4;
const EMBED: u8 = 5;
const FORMAT: u8 = 6;
const TYPE: u8 = 7;
const ANY: u8 = 8;
const DOC: u8 = 9;
const SKIP: u8 = 10;
const MOVE: u8 = 11;
const HAS_PARENT_SUB: u8 = 0b0010_0000;
const HAS_RIGHT_ORIGIN: u8 = 0b0100_0000;
const HAS_ORIGIN: u8 = 0b1000_0000;

const TYPE_XML_ELEMENT: u8 = 3;

/// Whether `bytes` is a v1 state vector that is safe to decode
pub fn check_state_vector(bytes: &[u8]) -> Result<(), Error> {
    let mut input = Cursor::new(bytes);
    for _ in 0..count(&mut input)? {
        let _client: u64 = input.read_var()?;
        let _clock: u32 = input.read_var()?;
    }
    Ok(())
}

/// Whether `bytes` is a v1 document update that is safe to decode
pub fn check_update(bytes: &[u8]) -> Result<(), Error> {
    count_elements(bytes).map(|_| ())
}

/// Checks an update like [`check_update`] and returns how many blocks and
/// values it holds. Each takes as little as a byte here and far more decoded,
/// so a caller that decodes many updates at once limits their sum.
pub fn count_elements(bytes: &[u8]) -> Result<usize, Error> {
    let mut input = Cursor::new(bytes);
    let mut elements = 0;
    for _ in 0..count(&mut input)? {
        let blocks = count(&mut input)?;
        let _client: u32 = input.read_var()?;
        let mut clock: u32 = input.read_var()?;
        for _ in 0..blocks {
            clock = advance(clock, block(&mut input, &mut elements)?)?;
        }
    }
    // Delete set: per client, ranges of a clock and a length
    for _ in 0..count(&mut input)? {
        let _client: u32 = input.read_var()?;
        for _ in 0..count(&mut input)? {
            let clock: u32 = input.read_var()?;
            let length: u32 = input.read_var()?;
            advance(clock, length)?;
        }
    }
    Ok(elements)
}

/// A number of elements. Every element takes at least a byte, so a count
/// beyond the rest of the input is false.
fn count(input: &mut Cursor) -> Result<usize, Error> {
    let count: u64 = input.read_var()?;
    let remaining = input.buf.len() - input.next;
    usize::try_from(count)
        .ok()
        .filter(|count| *count <= remaining)
        .ok_or_else(|| refused("a count exceeds the message"))
}

fn advance(clock: u32, length: u32) -> Result<u32, Error> {
    clock
        .checked_add(length)
        .ok_or_else(|| refused("a clock overflows"))
}

fn string<'a>(input: &'a mut Cursor) -> Result<&'a str, Error> {
    std::str::from_utf8(input.read_buf()?).map_err(|_| refused("a string is not UTF-8"))
}

fn id(input: &mut Cursor) -> Result<(), Error> {
    let _client: u32 = input.read_var()?;
    let _clock: u32 = input.read_var()?;
    Ok(())
}

/// Walks one block and returns how far it advances the client's clock.
fn block(input: &mut Cursor, elements: &mut usize) -> Result<u32, Error> {
    *elements += 1;
    let info = input.read_u8()?;
    match info {
        SKIP => return input.read_var(),
        GC => {
            let length = input.read_var()?;
            // yrs computes the range's last clock as start + length - 1.
            return if length > 0 {
                Ok(length)
            } else {
                Err(refused("a collected range is empty"))
            };
        }
        _ => {}
    }

    if info & HAS_ORIGIN != 0 {
        id(input)?;
    }
    if info & HAS_RIGHT_ORIGIN != 0 {
        id(input)?;
    }
    // A block without a neighbour names its parent.
    if info & (HAS_ORIGIN | HAS_RIGHT_ORIGIN) == 0 {
        let parent_is_root: u32 = input.read_var()?;
        if parent_is_root == 1 {
            string(input)?;
        } else {
            id(input)?;
        }
        if info & HAS_PARENT_SUB != 0 {
            string(input)?;
        }
    }
    content(input, info & 0b1111, elements)
}

/// Walks a block's content and returns its length in clock units.
fn content(input: &mut Cursor, tag: u8, elements: &mut usize) -> Result<u32, Error> {
    match tag {
        DELETED => return input.read_var(),
        JSON => {
            // yrs reads one string more than the length says.
            let strings = count(input)? + 1;
            for _ in 0..strings {
                string(input)?;
            }
            *elements += strings;
            return length(strings);
        }
        STRING => return length(string(input)?.encode_utf16().count()),
        ANY => {
            let values = count(input)?;
            for _ in 0..values {
                value(input, 0, elements)?;
            }
            return length(values);
        }
        BINARY => {
            input.read_buf()?;
        }
        EMBED => {
            string(input)?;
        }
        FORMAT => {
            string(input)?;
            string(input)?;
        }
        TYPE => {
            if input.read_u8()? == TYPE_XML_ELEMENT {
                string(input)?;
            }
        }
        DOC => {
            string(input)?;
            value(input, 0, elements)?;
        }
        MOVE => {
            let flags: i32 = input.read_var()?;
            id(input)?;
            let is_collapsed = flags & 1 != 0;
            if !is_collapsed {
                id(input)?;
            }
        }
        _ => return Err(Error::UnexpectedValue),
    }
    Ok(1)
}

fn length(elements: usize) -> Result<u32, Error> {
    u32::try_from(elements).map_err(|_| refused("a block is too long"))
}

/// Walks one plain value (`yrs::Any`).
fn value(input: &mut Cursor, depth: usize, elements: &mut usize) -> Result<(), Error> {
    *elements += 1;
    if depth > MAX_VALUE_DEPTH {
        return Err(refused("a value nests too deep"));
    }
    match input.read_u8()? {
        // undefined, null, true, false
        127 | 126 | 121 | 120 => {}
        125 => {
            let _integer: i64 = input.read_var()?;
        }
        124 => {
            input.read_f32()?;
        }
        123 => {
            input.read_f64()?;
        }
        122 => {
            input.read_i64()?;
        }
        119 => {
            string(input)?;
        }
        118 => {
            for _ in 0..count(input)? {
                string(input)?;
                value(input, depth + 1, elements)?;
            }
        }
        117 => {
            for _ in 0..count(input)? {
                value(input, depth + 1, elements)?;
            }
        }
        116 => {
            input.read_buf()?;
        }
        _ => return Err(Error::UnexpectedValue),
    }
    Ok(())
}

fn refused(reason: &str) -> Error {
    Error::Custom(format!("refused Yjs data: {reason}"))
}

#[cfg(test)]
mod tests;
