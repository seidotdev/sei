//! What the kernel refuses to a program that is kept apart, in the form `bwrap --seccomp` takes.
use std::io;

/// Opens the filter for the one that needs it, so nothing else that is started gets it too.
pub const OPEN: &str = "exec 3<\"$1\"; shift; exec \"$@\"";

pub const REFUSE: u32 = 0x0005_0000 | 1;
pub const UNKNOWN: u32 = 0x0005_0000 | 38;
pub const ALLOW: u32 = 0x7fff_0000;
const KILL: u32 = 0x8000_0000;

pub const LOAD: u16 = 0x20;
pub const EQUAL: u16 = 0x15;
const LEAST: u16 = 0x35;
pub const ANY: u16 = 0x45;
pub const END: u16 = 0x06;

/// Operation, how many to skip if it holds and if not, and its number.
pub type Step = (u16, u8, u8, u32);

/// Leaves the number of the call to look at. `kind` is the only processor whose numbers count.
pub fn begin(kind: u32) -> Vec<Step> {
    vec![
        (LOAD, 0, 0, 4),
        (EQUAL, 1, 0, kind),
        (END, 0, 0, KILL),
        (LOAD, 0, 0, 0),
        // The other numbers of a 64-bit Intel system would lead around these.
        (LEAST, 0, 1, 0x4000_0000),
        (END, 0, 0, REFUSE),
    ]
}

pub fn bytes(code: Vec<Step>) -> Vec<u8> {
    let bytes = |(code, yes, no, value): Step| {
        let [a, b] = code.to_ne_bytes();
        let [c, d, e, f] = value.to_ne_bytes();
        [a, b, yes, no, c, d, e, f]
    };
    code.into_iter().flat_map(bytes).collect()
}

/// For an agent's sandbox: no socket to the machine that this one is a guest of. Such sockets
/// belong to no network, so to have none does not end them. Under WSL they lead to Windows and
/// its drives.
pub fn agent(system: &str) -> io::Result<Vec<u8>> {
    const VSOCK: u32 = 40;
    /// It could open a socket without the call for that. Programs do without it.
    const IO_URING_SETUP: u32 = 425;
    let (kind, socket) = match system {
        "x86_64" => (0xc000_003e, 41),
        "aarch64" => (0xc000_00b7, 198),
        other => {
            let why = format!("Sei cannot keep a sandbox apart on {other}, so nothing runs in one");
            return Err(io::Error::new(io::ErrorKind::Unsupported, why));
        }
    };
    let mut code = begin(kind);
    code.extend([(EQUAL, 0, 1, IO_URING_SETUP), (END, 0, 0, UNKNOWN)]);
    code.extend([(EQUAL, 0, 3, socket), (LOAD, 0, 0, 16)]);
    code.extend([(EQUAL, 0, 1, VSOCK), (END, 0, 0, REFUSE)]);
    code.push((END, 0, 0, ALLOW));
    Ok(bytes(code))
}
