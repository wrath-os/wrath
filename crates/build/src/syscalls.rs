//! What a build may ask of the kernel. The filter refuses what no build needs and attackers do:
//! parts of the kernel with a history of bugs, namespaces a build would have root in, and
//! sockets its own network namespace doesn't hold. They're refused as a kernel without them does,
//! so what a build finds out about the kernel is also the same wherever it runs.

/// Refused as calls this kernel doesn't have.
const MISSING: [libc::c_long; 12] = [
    libc::SYS_add_key,
    libc::SYS_request_key,
    libc::SYS_keyctl,
    libc::SYS_bpf,
    libc::SYS_perf_event_open,
    libc::SYS_userfaultfd,
    libc::SYS_io_uring_setup,
    libc::SYS_io_uring_enter,
    libc::SYS_io_uring_register,
    libc::SYS_unshare,
    libc::SYS_setns,
    // Its flags are in memory, where a filter can't look. C libraries go on to `clone`.
    libc::SYS_clone3,
];

/// The kinds of sockets there are: a network namespace holds these, and not, say, `AF_VSOCK`,
/// which reaches a VM's host.
const SOCKETS: [libc::c_int; 4] = [
    libc::AF_UNIX,
    libc::AF_INET,
    libc::AF_INET6,
    libc::AF_NETLINK,
];

#[cfg(target_arch = "x86_64")]
const ARCH: u32 = 0xC000_003E;
#[cfg(target_arch = "aarch64")]
const ARCH: u32 = 0xC000_00B7;

/// Where x86-64 has a second set of the same calls, for 32-bit pointers.
const X32: u32 = 0x4000_0000;

/// Where the kernel puts what a call is for a filter to read: its number, the machine it's for,
/// and the low half of its first argument.
const NUMBER: u32 = 0;
const MACHINE: u32 = 4;
const FIRST: u32 = 16;

const ALLOW: u32 = 0x7FFF_0000;

fn refuse(errno: libc::c_int) -> u32 {
    0x0005_0000 | errno as u32
}

/// The filter, as the kernel takes it: a program of instructions, each a code, how many to skip
/// when a comparison holds and when it doesn't, and a value.
pub(crate) fn filter() -> Vec<u8> {
    let mut program: Vec<(u16, u8, u8, u32)> = Vec::new();
    let load = |at: u32| (0x20, 0, 0, at);
    let end = |result: u32| (0x06, 0, 0, result);
    // Each comparison skips what follows it when it doesn't hold.
    let unless_equal = |value: u32, skip: u8| (0x15, 0, skip, value);

    // A program for another kind of machine, such as 32-bit x86, would name calls differently.
    program.extend([load(MACHINE), (0x15, 1, 0, ARCH), end(refuse(libc::ENOSYS))]);
    program.extend([load(NUMBER), (0x35, 0, 1, X32), end(refuse(libc::ENOSYS))]);
    for call in MISSING {
        program.extend([unless_equal(call as u32, 1), end(refuse(libc::ENOSYS))]);
    }
    program.extend([
        unless_equal(libc::SYS_clone as u32, 4),
        load(FIRST),
        (0x45, 0, 1, libc::CLONE_NEWUSER as u32),
        end(refuse(libc::EPERM)),
        end(ALLOW),
    ]);
    // Either call makes a socket, whether or not its kind comes in pairs.
    program.extend([
        (0x15, 1, 0, libc::SYS_socketpair as u32),
        unless_equal(libc::SYS_socket as u32, 10),
        load(FIRST),
    ]);
    for kind in SOCKETS {
        program.extend([unless_equal(kind as u32, 1), end(ALLOW)]);
    }
    program.extend([end(refuse(libc::EAFNOSUPPORT)), end(ALLOW)]);
    program
        .into_iter()
        .flat_map(|(code, yes, no, value)| {
            let mut bytes = [0; 8];
            bytes[..2].copy_from_slice(&code.to_ne_bytes());
            bytes[2..4].copy_from_slice(&[yes, no]);
            bytes[4..].copy_from_slice(&value.to_ne_bytes());
            bytes
        })
        .collect()
}
