//! Runs a program one instruction after the other and writes down where it is, which
//! memory it touches and what its conditional jumps see. If that is the same for
//! different secrets, the compiled code did not depend on them. For x86-64 Linux.
//!
//! It is the processor itself that runs the code, so this also works for kernels
//! that valgrind cannot run: 3.25 has no AVX-512, VAES or GFNI.
//!
//! ```text
//! the program                          the test
//! read the secret from the arguments   Trace::of(&mut Command::new(program).arg(secret))
//! once with another secret, to warm up
//! between_marks(|| the_work(&secret))  the same with the next secret
//!                                      first.differences(&second)
//! ```
//!
//! What is written down for each instruction, from the first mark to the second:
//!
//! * its address, which shows every jump that goes another way;
//! * the address of the memory that it reads or writes, and the stack pointer;
//! * at a conditional jump the flags, also when it goes the same way for all secrets
//!   that were tried. A jump on "is this limb all ones" is never taken by chance, but
//!   the flags of the comparison are those of the limb.
//!
//! Divisions and square roots are counted, too.
//!
//! **What it does not find**: what depends on a secret so rarely that none of those
//! that were tried shows it, and has no conditional jump. An instruction whose time
//! depends on its operands, other than those that are counted. How *much* is written
//! by an instruction that stores a part of a vector, chosen by a mask. And as with
//! every test of compiled code, it holds for the build it ran in.
//!
//! The program runs without the randomisation of addresses, so that the same block of
//! memory has the same address every time. It must be given arguments of the same
//! length for every secret, and must keep the secret in the same place.

use std::collections::{HashMap, HashSet};
use std::ffi::{c_int, c_long, c_uint, c_ulong};
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::process::{Command, Stdio};

mod decode;

use decode::{Instruction, Kind};

// SAFETY: as declared in <sys/ptrace.h>, <sys/wait.h>, <sys/personality.h> and
// <signal.h>. A `pid_t` is an `int`.
unsafe extern "C" {
    fn ptrace(request: c_uint, ...) -> c_long;
    fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
    fn personality(persona: c_ulong) -> c_int;
    fn raise(signal: c_int) -> c_int;
}
const PTRACE_TRACEME: c_uint = 0;
const PTRACE_SINGLESTEP: c_uint = 9;
const PTRACE_GETREGS: c_uint = 12;
const PTRACE_SETOPTIONS: c_uint = 0x4200;
const PTRACE_O_EXITKILL: c_long = 0x10_0000;
const ADDR_NO_RANDOMIZE: c_ulong = 0x4_0000;
const ASK_PERSONALITY: c_ulong = 0xffff_ffff;
const SIGTRAP: c_int = 5;
const SIGUSR1: c_int = 10;

/// `struct user_regs_struct`: r15 r14 r13 r12 rbp rbx r11 r10 r9 r8 rax rcx rdx rsi rdi
/// orig_rax rip cs eflags rsp ss fs_base gs_base ds es fs gs.
#[derive(Clone, Copy)]
#[repr(C)]
struct Registers([u64; 27]);

impl Registers {
    /// Where the registers are that instructions count from rax to r15.
    const PLACES: [usize; 16] = [10, 11, 12, 5, 19, 4, 13, 14, 9, 8, 7, 6, 3, 2, 1, 0];

    fn general(&self, number: u8) -> u64 {
        self.0[Self::PLACES[usize::from(number)]]
    }
    fn rip(&self) -> u64 {
        self.0[16]
    }
    fn flags(&self) -> u64 {
        self.0[18]
    }
}

/// In the program that is traced: runs `f`, and only that is traced. The program ends
/// there, as whoever traces it has seen enough.
///
/// # Panics
///
/// If the program was not started by [`Trace::of`], or may not be traced.
pub fn between_marks(f: impl FnOnce()) {
    // SAFETY: it asks for the parent to trace this thread, and touches no memory.
    let asked = unsafe { ptrace(PTRACE_TRACEME, 0, 0, 0) };
    assert_eq!(
        asked,
        0,
        "PTRACE_TRACEME: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: the parent sees the signal instead of this program.
    unsafe { raise(SIGUSR1) };
    f();
    // SAFETY: as before.
    unsafe { raise(SIGUSR1) };
    unreachable!("nobody stopped this program at the second mark");
}

/// One instruction as it ran.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Step {
    /// Where the instruction is.
    at: u64,
    /// The addresses that it uses, mixed into one number, with the stack pointer.
    memory: u64,
    /// At a conditional jump, what it could have looked at.
    condition: u64,
}

/// What a program did between the marks.
pub struct Trace {
    steps: Vec<Step>,
    /// Where the file of the program begins in memory.
    base: u64,
    jumps: HashSet<u64>,
    divisions: HashSet<u64>,
}

impl Trace {
    /// Runs the program, which calls [`between_marks`].
    ///
    /// # Panics
    ///
    /// If it cannot be traced, does not come to the marks, or runs an instruction whose
    /// memory cannot be told: one that this does not know, or one that takes addresses
    /// out of a vector. A test that did not see everything should not pass.
    #[must_use]
    pub fn of(command: &mut Command) -> Self {
        // SAFETY: it changes how programs are loaded that this thread starts.
        unsafe {
            let now = personality(ASK_PERSONALITY);
            assert!(now >= 0 && personality(now as c_ulong | ADDR_NO_RANDOMIZE) >= 0);
        }
        let mut child = command
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .expect("the program starts");
        let pid = child.id() as c_int;
        // Waits until it has been stopped by one of these signals, and says by which.
        let stopped_by = |signals: &[c_int], instead: &str| {
            let mut status = 0;
            // SAFETY: `status` may be written.
            let waited = unsafe { waitpid(pid, &raw mut status, 0) };
            assert_eq!(waited, pid, "waitpid: {}", std::io::Error::last_os_error());
            // The low byte says that it was stopped and has not ended, the next by what.
            let signal = status >> 8 & 0xff;
            assert!(
                status & 0xff == 0x7f && signals.contains(&signal),
                "{instead}: status {status:#x}"
            );
            signal
        };
        stopped_by(&[SIGUSR1], "the program did not come to the first mark");
        let mut registers = Registers([0; 27]);
        // SAFETY: the program is ours and is stopped. When this one ends, it ends too.
        let set = unsafe { ptrace(PTRACE_SETOPTIONS, pid, 0, PTRACE_O_EXITKILL) };
        assert_eq!(set, 0);
        let memory = File::open(format!("/proc/{pid}/mem")).expect("the program's memory");
        let maps = std::fs::read_to_string(format!("/proc/{pid}/maps")).expect("its map");
        let base = maps.split('-').next().expect("a first line");
        let mut trace = Self {
            steps: Vec::new(),
            base: u64::from_str_radix(base, 16).expect("an address"),
            jumps: HashSet::new(),
            divisions: HashSet::new(),
        };
        let mut known = HashMap::new();
        loop {
            // SAFETY: the program is stopped, and `registers` is as large as the kernel's.
            let got = unsafe { ptrace(PTRACE_GETREGS, pid, 0, &raw mut registers) };
            assert_eq!(got, 0, "PTRACE_GETREGS");
            let at = registers.rip();
            let instruction = known.entry(at).or_insert_with(|| {
                // An instruction is 15 bytes at most, and there may be less before the end
                // of the page.
                let mut bytes = [0u8; 16];
                let n = memory.read_at(&mut bytes, at).expect("the instruction");
                Instruction::decode(&bytes[..n])
                    .unwrap_or_else(|| panic!("at {at:#x}, unknown: {bytes:02x?}"))
            });
            trace.add(&registers, instruction);
            // SAFETY: the program is stopped, and goes on for one instruction.
            let went_on = unsafe { ptrace(PTRACE_SINGLESTEP, pid, 0, 0) };
            assert_eq!(went_on, 0, "PTRACE_SINGLESTEP");
            let instead = "the program did not come to the second mark";
            if stopped_by(&[SIGTRAP, SIGUSR1], instead) == SIGUSR1 {
                break;
            }
        }
        // It is stopped at the second mark, and has nothing left to do.
        child.kill().and_then(|()| child.wait()).expect("its end");
        trace
    }

    fn add(&mut self, registers: &Registers, instruction: &Instruction) {
        let at = registers.rip();
        let mut memory = registers.general(4);
        for address in &instruction.memory {
            let address = address.value(|n| registers.general(n));
            memory = (memory.rotate_left(23) ^ address).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        }
        let condition = match instruction.kind {
            Kind::Jump { flags, counter } => {
                self.jumps.insert(at);
                let count = if counter { registers.general(1) } else { 0 };
                (registers.flags() & flags) ^ count.rotate_left(16)
            }
            Kind::Division => {
                self.divisions.insert(at);
                0
            }
            Kind::Other => 0,
        };
        self.steps.push(Step {
            at,
            memory,
            condition,
        });
    }

    /// How many instructions ran.
    #[must_use]
    pub fn steps(&self) -> usize {
        self.steps.len()
    }

    /// How many conditional jumps there are in what ran, each counted once.
    #[must_use]
    pub fn conditional_jumps(&self) -> usize {
        self.jumps.len()
    }

    /// Where the divisions and square roots are that ran, as places in the file of the
    /// program, for `addr2line` or `objdump`.
    #[must_use]
    pub fn divisions(&self) -> Vec<String> {
        self.divisions.iter().map(|at| self.place(*at)).collect()
    }

    fn place(&self, at: u64) -> String {
        format!("{:#x}", at.wrapping_sub(self.base))
    }

    /// Where `other` did something else: up to 20 places in the file of the program, each
    /// once, and nothing after the first jump that went another way.
    #[must_use]
    pub fn differences(&self, other: &Self) -> Vec<String> {
        let mut found = Vec::new();
        let mut before = 0;
        for (a, b) in self.steps.iter().zip(&other.steps) {
            let what = if a.at != b.at {
                format!("{}: another way after this", self.place(before))
            } else if a.memory != b.memory {
                format!("{}: another address", self.place(a.at))
            } else if a.condition != b.condition {
                format!("{}: a condition", self.place(a.at))
            } else {
                String::new()
            };
            if !what.is_empty() && !found.contains(&what) {
                found.push(what);
            }
            if a.at != b.at || found.len() == 20 {
                return found;
            }
            before = a.at;
        }
        if self.steps.len() != other.steps.len() {
            found.push(format!("{} or {} steps", self.steps(), other.steps()));
        }
        found
    }
}
