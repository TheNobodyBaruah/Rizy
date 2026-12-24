//! How Rizy and the first program in a virtual machine talk to each other.
//!
//! The build script compiles this file a second time, as part of that program, so it uses only the
//! standard library.

use std::io::{self, Read, Write};

/// The port of the machine's socket on which Rizy waits for its first program.
pub const CONTROL: u32 = 5000;
/// The one that leads to the network gate.
pub const GATE: u32 = 5001;

/// To the machine: what to run, as made by [`pack`].
pub const JOB: u8 = 1;
/// In both directions: part of an archive of files. An empty part ends it.
pub const FILES: u8 = 2;
/// To the machine: part of the program's input. An empty part ends it.
pub const INPUT: u8 = 3;
/// From the machine: why nothing was started or, after [`STARTED`], why the result is unknown.
/// Nothing follows.
pub const FAILED: u8 = 4;
/// From the machine: the program is started now.
pub const STARTED: u8 = 5;
/// From the machine: part of the program's output.
pub const OUT: u8 = 6;
/// From the machine: part of its error messages.
pub const ERR: u8 = 7;
/// From the machine: files that are gone, each followed by a zero byte.
pub const GONE: u8 = 8;
/// From the machine: the exit code. Nothing follows.
pub const END: u8 = 9;

/// The longest message, apart from the job.
pub const LONGEST: usize = 64 << 10;

/// Lists of byte strings, as [`pack`] writes them.
pub type Lists = Vec<Vec<Vec<u8>>>;

/// What comes before the content of a message.
pub fn head(kind: u8, length: usize) -> [u8; 5] {
    let [a, b, c, d] = u32::try_from(length).unwrap_or(u32::MAX).to_le_bytes();
    [kind, a, b, c, d]
}

/// The kind and the length that such a head states.
pub fn read_head([kind, a, b, c, d]: [u8; 5]) -> (u8, usize) {
    let length = u32::from_le_bytes([a, b, c, d]);
    (kind, usize::try_from(length).unwrap_or(usize::MAX))
}

/// Writes one message.
pub fn send(to: &mut impl Write, kind: u8, content: &[u8]) -> io::Result<()> {
    to.write_all(&head(kind, content.len()))?;
    to.write_all(content)
}

/// Reads one message.
pub fn receive(from: &mut impl Read) -> io::Result<(u8, Vec<u8>)> {
    let mut start = [0; 5];
    from.read_exact(&mut start)?;
    let (kind, length) = read_head(start);
    let mut content = vec![0; length];
    from.read_exact(&mut content)?;
    Ok((kind, content))
}

/// Writes lists of byte strings into one.
pub fn pack(lists: &Lists) -> Vec<u8> {
    let mut packed = Vec::new();
    let number = |length: usize| head(0, length)[1..].to_vec();
    packed.extend(number(lists.len()));
    for list in lists {
        packed.extend(number(list.len()));
        for text in list {
            packed.extend(number(text.len()));
            packed.extend(text);
        }
    }
    packed
}

/// The reverse of [`pack`], or nothing if it was not made by it.
pub fn unpack(mut packed: &[u8]) -> Option<Lists> {
    let from = &mut packed;
    let lists = (0..number(from)?).map(|_| {
        let texts = (0..number(from)?).map(|_| {
            let length = number(from)?;
            let (text, rest) = from.split_at_checked(length)?;
            *from = rest;
            Some(text.to_vec())
        });
        texts.collect()
    });
    let lists = lists.collect::<Option<_>>()?;
    packed.is_empty().then_some(lists)
}

fn number(from: &mut &[u8]) -> Option<usize> {
    let (number, rest) = from.split_first_chunk()?;
    *from = rest;
    usize::try_from(u32::from_le_bytes(*number)).ok()
}
