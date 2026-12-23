//! The filter for system calls: a small program that the kernel runs before each one.
//!
//! A network namespace of its own keeps a program off the network, but not off `AF_VSOCK`, which
//! reaches the machine that hosts this one. Under WSL that is Windows.

/// The number that the kernel gives this kind of processor, and its numbers for the calls below.
struct Processor {
    id: u32,
    socket: u32,
    /// `io_uring_setup`, `add_key`, `request_key`, `keyctl`, `bpf`, `perf_event_open` and
    /// `userfaultfd`. The first opens sockets unseen, the next three reach the user's keyrings,
    /// and the others are of use mainly for attacks on the kernel.
    forbidden: [u32; 7],
}

const PROCESSOR: Option<Processor> = if cfg!(target_arch = "x86_64") {
    Some(Processor {
        id: 0xC000_003E,
        socket: 41,
        forbidden: [425, 248, 249, 250, 321, 298, 323],
    })
} else if cfg!(target_arch = "aarch64") {
    Some(Processor {
        id: 0xC000_00B7,
        socket: 198,
        forbidden: [425, 217, 218, 219, 280, 241, 282],
    })
} else {
    None
};

const LOAD: u16 = 0x20;
const IF_EQUAL: u16 = 0x15;
const IF_AT_LEAST: u16 = 0x35;
const RETURN: u16 = 0x06;

const ALLOW: u32 = 0x7FFF_0000;
/// Fails the call with `EPERM`.
const DENY: u32 = 0x0005_0001;
const KILL: u32 = 0x8000_0000;

/// Offsets in what the kernel shows the filter.
const NUMBER: u32 = 0;
const PROCESSOR_ID: u32 = 4;
const FIRST_ARGUMENT: u32 = 16;

/// Calls from here on use another numbering, in which the checks below would miss.
const OTHER_NUMBERING: u32 = 0x4000_0000;
const AF_UNIX: u32 = 1;
const AF_INET: u32 = 2;

/// The filter in the form that the kernel reads, or nothing for an unknown processor. With a gate,
/// programs may also use IPv4, which reaches nothing but their own sandbox.
pub fn filter(has_gate: bool) -> Option<Vec<u8>> {
    let processor = PROCESSOR?;
    // Operation, how many steps to skip if true and if false, value.
    let mut steps = vec![
        (LOAD, 0, 0, PROCESSOR_ID),
        (IF_EQUAL, 1, 0, processor.id),
        (RETURN, 0, 0, KILL),
        (LOAD, 0, 0, NUMBER),
        (IF_AT_LEAST, 0, 1, OTHER_NUMBERING),
        (RETURN, 0, 0, DENY),
    ];
    for number in processor.forbidden {
        steps.extend([(IF_EQUAL, 0, 1, number), (RETURN, 0, 0, DENY)]);
    }
    steps.extend([
        (IF_EQUAL, 1, 0, processor.socket),
        (RETURN, 0, 0, ALLOW),
        // Only the lower half: the kernel ignores the rest of this argument as well.
        (LOAD, 0, 0, FIRST_ARGUMENT),
        (IF_EQUAL, 0, 1, AF_UNIX),
        (RETURN, 0, 0, ALLOW),
        (IF_EQUAL, 0, 1, if has_gate { AF_INET } else { AF_UNIX }),
        (RETURN, 0, 0, ALLOW),
        (RETURN, 0, 0, DENY),
    ]);
    let encode = |(operation, yes, no, value): (u16, u8, u8, u32)| {
        let [a, b] = operation.to_ne_bytes();
        let [c, d, e, f] = value.to_ne_bytes();
        [a, b, yes, no, c, d, e, f]
    };
    Some(steps.into_iter().flat_map(encode).collect())
}
