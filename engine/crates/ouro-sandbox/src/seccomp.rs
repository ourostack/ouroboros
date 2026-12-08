//! A tiny classic-BPF program builder for seccomp: refuse a fixed list of dangerous syscalls
//! and, when network denial is required, every `socket()` that is not `AF_UNIX`. The program
//! is built in the parent so the child only has to install it.

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Insn {
    pub code: u16,
    pub jt: u8,
    pub jf: u8,
    pub k: u32,
}

const LD_W_ABS: u16 = 0x20;
const JEQ_K: u16 = 0x15;
const JGE_K: u16 = 0x35;
const RET_K: u16 = 0x06;

pub const RET_ALLOW: u32 = 0x7fff_0000;
pub const RET_KILL_PROCESS: u32 = 0x8000_0000;
pub const RET_ERRNO: u32 = 0x0005_0000;
pub const AF_UNIX: u32 = 1;
const EPERM: u32 = 1;

const OFFSET_NR: u32 = 0;
const OFFSET_ARCH: u32 = 4;
const OFFSET_ARG0: u32 = 16;
const X32_BIT: u32 = 0x4000_0000;

pub struct FilterSpec<'a> {
    pub audit_arch: u32,
    /// True on x86-64, where the x32 syscall ABI shares the arch value.
    pub reject_x32: bool,
    pub denied: &'a [u32],
    /// `Some(socket syscall number)` denies every non-`AF_UNIX` socket.
    pub deny_inet_socket: Option<u32>,
}

fn insn(code: u16, jt: u8, jf: u8, k: u32) -> Insn {
    Insn { code, jt, jf, k }
}

pub fn build(spec: &FilterSpec<'_>) -> Vec<Insn> {
    let mut p = vec![
        insn(LD_W_ABS, 0, 0, OFFSET_ARCH),
        insn(JEQ_K, 1, 0, spec.audit_arch),
        insn(RET_K, 0, 0, RET_KILL_PROCESS),
        insn(LD_W_ABS, 0, 0, OFFSET_NR),
    ];
    if spec.reject_x32 {
        p.push(insn(JGE_K, 0, 1, X32_BIT));
        p.push(insn(RET_K, 0, 0, RET_KILL_PROCESS));
    }
    for nr in spec.denied {
        p.push(insn(JEQ_K, 0, 1, *nr));
        p.push(insn(RET_K, 0, 0, RET_ERRNO | EPERM));
    }
    if let Some(socket) = spec.deny_inet_socket {
        p.push(insn(JEQ_K, 0, 4, socket));
        p.push(insn(LD_W_ABS, 0, 0, OFFSET_ARG0));
        p.push(insn(JEQ_K, 1, 0, AF_UNIX));
        p.push(insn(RET_K, 0, 0, RET_ERRNO | EPERM));
        p.push(insn(LD_W_ABS, 0, 0, OFFSET_NR));
    }
    p.push(insn(RET_K, 0, 0, RET_ALLOW));
    p
}

/// Minimal interpreter for the opcodes `build` emits, used to prove the program's behaviour.
pub fn evaluate(program: &[Insn], arch: u32, nr: u32, arg0: u32) -> u32 {
    let (mut acc, mut pc) = (0u32, 0usize);
    while let Some(i) = program.get(pc) {
        pc += 1;
        match i.code {
            LD_W_ABS => {
                acc = match i.k {
                    OFFSET_NR => nr,
                    OFFSET_ARCH => arch,
                    OFFSET_ARG0 => arg0,
                    _ => 0,
                }
            }
            JEQ_K => pc += usize::from(if acc == i.k { i.jt } else { i.jf }),
            JGE_K => pc += usize::from(if acc >= i.k { i.jt } else { i.jf }),
            RET_K => return i.k,
            _ => return RET_KILL_PROCESS,
        }
    }
    RET_KILL_PROCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    const ARCH: u32 = 0xC000_003E;

    fn filter() -> Vec<Insn> {
        build(&FilterSpec {
            audit_arch: ARCH,
            reject_x32: true,
            denied: &[101, 165],
            deny_inet_socket: Some(41),
        })
    }

    #[test]
    fn denies_listed_syscalls_with_eperm_and_allows_others() {
        let p = filter();
        assert_eq!(evaluate(&p, ARCH, 101, 0), RET_ERRNO | 1);
        assert_eq!(evaluate(&p, ARCH, 165, 0), RET_ERRNO | 1);
        assert_eq!(evaluate(&p, ARCH, 1, 0), RET_ALLOW);
    }

    #[test]
    fn sockets_are_unix_only() {
        let p = filter();
        assert_eq!(evaluate(&p, ARCH, 41, AF_UNIX), RET_ALLOW);
        assert_eq!(evaluate(&p, ARCH, 41, 2), RET_ERRNO | 1);
        assert_eq!(evaluate(&p, ARCH, 41, 10), RET_ERRNO | 1);
        assert_eq!(evaluate(&p, ARCH, 42, 2), RET_ALLOW);
    }

    #[test]
    fn foreign_arch_and_x32_are_killed() {
        let p = filter();
        assert_eq!(evaluate(&p, 0x4000_0003, 1, 0), RET_KILL_PROCESS);
        assert_eq!(evaluate(&p, ARCH, X32_BIT | 1, 0), RET_KILL_PROCESS);
    }

    #[test]
    fn without_network_denial_sockets_pass() {
        let p = build(&FilterSpec {
            audit_arch: ARCH,
            reject_x32: false,
            denied: &[],
            deny_inet_socket: None,
        });
        assert_eq!(evaluate(&p, ARCH, 41, 2), RET_ALLOW);
    }
}
