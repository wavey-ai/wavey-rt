//! What an instruction of x86-64 does with memory and with the flags: as much of the
//! instruction set as that takes. From the "Intel 64 and IA-32 Architectures Software
//! Developer's Manual", volume 2, chapter 2 (the format) and appendix A (the maps).

/// A place in memory, without what is the same every time the instruction runs: the
/// displacement, and where the instruction itself is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Address {
    /// base + index·scale; either may be missing.
    Sum {
        base: Option<u8>,
        index: Option<(u8, u8)>,
    },
    /// The bit of this number of a string of bits in memory, which may be far away.
    Bit(u8),
    /// The lowest byte of rax: `xlat`.
    Al,
}

impl Address {
    /// What it comes to, given the registers.
    pub(super) fn value(self, register: impl Fn(u8) -> u64) -> u64 {
        match self {
            Self::Sum { base, index } => {
                let index = index.map_or(0, |(r, scale)| register(r).wrapping_mul(scale.into()));
                base.map_or(0, register).wrapping_add(index)
            }
            Self::Bit(r) => register(r) >> 3,
            Self::Al => register(RAX) & 0xff,
        }
    }
}

/// What else there is to know.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    /// A conditional jump: the flags to compare, and whether it looks at rcx.
    Jump { flags: u64, counter: bool },
    /// A division or a square root, of integers or of floating-point numbers.
    Division,
    /// Anything else.
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Instruction {
    pub(super) memory: Vec<Address>,
    pub(super) kind: Kind,
}

const CF: u64 = 1;
const PF: u64 = 1 << 2;
const ZF: u64 = 1 << 6;
const SF: u64 = 1 << 7;
const OF: u64 = 1 << 11;

const RAX: u8 = 0;
const RCX: u8 = 1;
const RBX: u8 = 3;
const RBP: u8 = 5;
const RSI: u8 = 6;
const RDI: u8 = 7;

const fn at(base: u8) -> Address {
    Address::Sum {
        base: Some(base),
        index: None,
    }
}

impl Instruction {
    /// The instruction that `code` begins with, or `None` if this does not know it, or
    /// if it takes its addresses out of a vector.
    pub(super) fn decode(code: &[u8]) -> Option<Self> {
        let mut code = code.iter().copied();
        let mut byte = code.next()?;
        let mut repeated = false;
        while matches!(
            byte,
            0x66 | 0x67 | 0xf2 | 0xf3 | 0x2e | 0x36 | 0x3e | 0x26 | 0x64 | 0x65 | 0xf0
        ) {
            repeated |= matches!(byte, 0xf2 | 0xf3);
            byte = code.next()?;
        }
        // Bit 3 of the numbers of the registers.
        let (mut r, mut x, mut b) = (0, 0, 0);
        let mut vector = false;
        if byte & 0xf0 == 0x40 {
            (r, x, b) = ((byte >> 2 & 1) << 3, (byte >> 1 & 1) << 3, (byte & 1) << 3);
            byte = code.next()?;
        }
        // The table that the operation code is looked up in: 1 is that after 0F, 2 after 0F 38
        // and 3 after 0F 3A, and there are more with EVEX.
        let map = match byte {
            0xc5 => {
                vector = true;
                code.next()?;
                1
            }
            0xc4 | 0x62 => {
                vector = true;
                let first = code.next()?;
                (x, b) = ((!first >> 6 & 1) << 3, (!first >> 5 & 1) << 3);
                for _ in 0..if byte == 0x62 { 2 } else { 1 } {
                    code.next()?;
                }
                match first & if byte == 0x62 { 7 } else { 31 } {
                    0 => return None,
                    map => map,
                }
            }
            0x0f => match code.next()? {
                0x38 => 2,
                0x3a => 3,
                second => return Self::second(second, &mut code, vector, [r, x, b]),
            },
            _ => return Self::first(byte, &mut code, repeated, [r, x, b]),
        };
        let operation = code.next()?;
        if map == 1 {
            return Self::second(operation, &mut code, vector, [r, x, b]);
        }
        // Gathers and scatters: the addresses are in a vector.
        if map == 2 && vector && matches!(operation, 0x90..=0x93 | 0xa0..=0xa3 | 0xc6 | 0xc7) {
            return None;
        }
        // Half precision has the divisions and square roots of `second` in map 5.
        let kind = if map == 5 && matches!(operation, 0x51 | 0x5e) {
            Kind::Division
        } else {
            Kind::Other
        };
        let (memory, ..) = operand(&mut code, x, b)?;
        Some(Self {
            memory: memory.into_iter().collect(),
            kind,
        })
    }

    /// The operation codes of one byte.
    fn first(
        operation: u8,
        code: &mut impl Iterator<Item = u8>,
        repeated: bool,
        [_, x, b]: [u8; 3],
    ) -> Option<Self> {
        let mut kind = Kind::Other;
        let memory = match operation {
            // Arithmetic, one operand of which may be in memory, and with a constant.
            0x00..=0x3f if operation & 7 < 4 => operand(code, x, b)?.0.into_iter().collect(),
            0x00..=0x3f if operation & 7 < 6 => vec![],
            // push and pop, call and return: the stack pointer is always looked at.
            0x50..=0x5f | 0x68 | 0x6a | 0x9c | 0x9d | 0xc2 | 0xc3 | 0xe8 => vec![],
            0x70..=0x7f => {
                kind = conditional(operation);
                vec![]
            }
            // lea: an address, but nothing is read there.
            0x8d => vec![],
            0xf6 | 0xf7 => {
                let (memory, field) = operand(code, x, b)?;
                if field >= 6 {
                    kind = Kind::Division;
                }
                memory.into_iter().collect()
            }
            0x63 | 0x69 | 0x6b | 0x80..=0x8c | 0x8e => operand(code, x, b)?.0.into_iter().collect(),
            0x8f => {
                let (memory, field) = operand(code, x, b)?;
                // pop; anything else is one of AMD's old XOP instructions.
                if field != 0 {
                    return None;
                }
                memory.into_iter().collect()
            }
            0xc0 | 0xc1 | 0xc6 | 0xc7 | 0xd0..=0xd3 | 0xfe | 0xff => {
                operand(code, x, b)?.0.into_iter().collect()
            }
            0x90..=0x99 | 0x9e | 0x9f | 0xa8 | 0xa9 | 0xb0..=0xbf | 0xcc => vec![],
            0xe9 | 0xeb | 0xf5 | 0xf8..=0xfd => vec![],
            // From and to a fixed address.
            0xa0..=0xa3 => vec![],
            // Strings: movs, cmps, stos, lods and scas.
            0xa4..=0xa7 => vec![at(RSI), at(RDI)],
            0xaa | 0xab | 0xae | 0xaf => vec![at(RDI)],
            0xac | 0xad => vec![at(RSI)],
            // leave
            0xc9 => vec![at(RBP)],
            // xlat
            0xd7 => vec![at(RBX), Address::Al],
            // loopne, loope, loop and jrcxz
            0xe0..=0xe3 => {
                kind = Kind::Jump {
                    flags: if operation < 0xe2 { ZF } else { 0 },
                    counter: true,
                };
                vec![]
            }
            _ => return None,
        };
        let mut memory: Vec<Address> = memory;
        if repeated && matches!(operation, 0xa4..=0xa7 | 0xaa..=0xaf) {
            memory.push(at(RCX));
        }
        Some(Self { memory, kind })
    }

    /// The operation codes after 0F. With VEX and EVEX they are the same instructions, on
    /// vectors.
    fn second(
        operation: u8,
        code: &mut impl Iterator<Item = u8>,
        vector: bool,
        [r, x, b]: [u8; 3],
    ) -> Option<Self> {
        let plain = |memory: Vec<Address>, kind| Some(Self { memory, kind });
        match operation {
            // emms, vzeroupper and vzeroall
            0x77 => return plain(vec![], Kind::Other),
            // syscall, ud2, rdtsc, push and pop of fs and gs, cpuid, bswap
            0x05 | 0x0b | 0x31 | 0xa0..=0xa2 | 0xa8 | 0xa9 | 0xc8..=0xcf if !vector => {
                return plain(vec![], Kind::Other)
            }
            0x80..=0x8f if !vector => return plain(vec![], conditional(operation)),
            // Those that nobody has a use for here, and 3DNow.
            0x04 | 0x06..=0x0a | 0x0c | 0x0e | 0x0f | 0x24..=0x27 | 0x30 | 0x32..=0x3f | 0xaa
                if !vector =>
            {
                return None
            }
            _ => {}
        }
        let mut look = code.by_ref().peekable();
        let field = (*look.peek()? >> 3 & 7) | r;
        let (memory, _) = operand(&mut look, x, b)?;
        let mut memory: Vec<Address> = memory.into_iter().collect();
        let mut kind = Kind::Other;
        match operation {
            // Something to do nothing with, and endbr64.
            0x19..=0x1f if !vector => memory.clear(),
            0x51 | 0x5e => kind = Kind::Division,
            // bt, bts, btr and btc, with the number of the bit in a register.
            0xa3 | 0xab | 0xb3 | 0xbb if !vector && !memory.is_empty() => {
                memory.push(Address::Bit(field));
            }
            // maskmovdqu
            0xf7 => memory.push(at(RDI)),
            _ => {}
        }
        Some(Self { memory, kind })
    }
}

/// The flags to compare at a conditional jump. What it goes by, and the others that the
/// same comparison sets: they tell apart what the jump may treat alike. All but the
/// carry, if the jump does not look at it: there are loops around long additions, whose
/// counting (`dec`) leaves the carry of the addition as it was.
fn conditional(operation: u8) -> Kind {
    let carry = if matches!(operation & 0xf, 2 | 3 | 6 | 7) {
        CF
    } else {
        0
    };
    Kind::Jump {
        flags: carry | PF | ZF | SF | OF,
        counter: false,
    }
}

/// Reads the ModRM byte, and the SIB byte if there is one: the memory, if the operand
/// is in memory and not in a register, and the field in the middle.
fn operand(code: &mut impl Iterator<Item = u8>, x: u8, b: u8) -> Option<(Option<Address>, u8)> {
    let modrm = code.next()?;
    let (mode, field, low) = (modrm >> 6, modrm >> 3 & 7, modrm & 7);
    if mode == 3 {
        return Some((None, field));
    }
    if low == 4 {
        let sib = code.next()?;
        let (scale, index, base) = (1 << (sib >> 6), sib >> 3 & 7 | x, sib & 7);
        return Some((
            Some(Address::Sum {
                // No base, but a displacement.
                base: (base != 5 || mode != 0).then_some(base | b),
                index: (index != 4).then_some((index, scale)),
            }),
            field,
        ));
    }
    let address = Address::Sum {
        // Relative to the instruction.
        base: (low != 5 || mode != 0).then_some(low | b),
        index: None,
    };
    Some((Some(address), field))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sum(base: Option<u8>, index: Option<(u8, u8)>) -> Vec<Address> {
        vec![Address::Sum { base, index }]
    }

    /// Instructions and what they do with memory; the bytes are those that the GNU
    /// assembler makes of the text next to them.
    #[test]
    fn memory() {
        let r = |n: u8| Some(n);
        for (code, want) in [
            // mov rax, [rbx + rcx*8]
            (&[0x48, 0x8b, 0x04, 0xcb][..], sum(r(3), Some((1, 8)))),
            // mov r9, [r12 + r13*1 + 0x40]
            (&[0x4f, 0x8b, 0x4c, 0x2c, 0x40], sum(r(12), Some((13, 1)))),
            // mov rax, [rsp + 8]
            (&[0x48, 0x8b, 0x44, 0x24, 0x08], sum(r(4), None)),
            // mov eax, [rip + 0x10]
            (&[0x8b, 0x05, 0x10, 0, 0, 0], sum(None, None)),
            // mov eax, [rdx*4 + 0x10]
            (&[0x8b, 0x04, 0x95, 0x10, 0, 0, 0], sum(None, Some((2, 4)))),
            // mov rax, rbx
            (&[0x48, 0x89, 0xd8], vec![]),
            // lea rax, [rbx + rcx*8]
            (&[0x48, 0x8d, 0x04, 0xcb], vec![]),
            // vmovdqu ymm0, [rsi + rdi*2]
            (&[0xc5, 0xfe, 0x6f, 0x04, 0x7e], sum(r(6), Some((7, 2)))),
            // vpaddq ymm1, ymm2, [r10 + r11*8]
            (
                &[0xc4, 0x81, 0x6d, 0xd4, 0x0c, 0xda],
                sum(r(10), Some((11, 8))),
            ),
            // vmovdqu64 zmm16, [r12 + 0x40]
            (
                &[0x62, 0xc1, 0xfe, 0x48, 0x6f, 0x44, 0x24, 0x01],
                sum(r(12), None),
            ),
            // vpmadd52luq ymm17, ymm18, [rax + r9*4]
            (
                &[0x62, 0xa2, 0xed, 0x20, 0xb4, 0x0c, 0x88],
                sum(r(0), Some((9, 4))),
            ),
            // rep stosq
            (&[0xf3, 0x48, 0xab], vec![at(RDI), at(RCX)]),
            // bt [rdi], rax
            (&[0x48, 0x0f, 0xa3, 0x07], vec![at(RDI), Address::Bit(0)]),
            // bt rdi, rax
            (&[0x48, 0x0f, 0xa3, 0xc7], vec![]),
            // addr32 call: a prefix that does nothing, as a linker puts there to fill up
            (&[0x67, 0xe8, 0, 0, 0, 0], vec![]),
            // nop word ptr cs:[rax + rax*1]
            (&[0x66, 0x2e, 0x0f, 0x1f, 0x84, 0, 0, 0, 0, 0], vec![]),
        ] {
            let got = Instruction::decode(code).expect("a known instruction");
            assert_eq!(got.memory, want, "{code:02x?}");
            assert_eq!(got.kind, Kind::Other, "{code:02x?}");
        }
    }

    #[test]
    fn jumps_and_divisions() {
        let kind = |code: &[u8]| Instruction::decode(code).expect("known").kind;
        let jump = |flags, counter| Kind::Jump { flags, counter };
        // jne, near and far; jb; jrcxz
        assert_eq!(kind(&[0x75, 0]), jump(PF | ZF | SF | OF, false));
        assert_eq!(
            kind(&[0x0f, 0x85, 0, 0, 0, 0]),
            jump(PF | ZF | SF | OF, false)
        );
        assert_eq!(kind(&[0x72, 0]), jump(CF | PF | ZF | SF | OF, false));
        assert_eq!(kind(&[0xe3, 0]), jump(0, true));
        // div rcx; idiv dword ptr [rsp]; divsd xmm0, xmm1; vsqrtpd ymm0, ymm1
        assert_eq!(kind(&[0x48, 0xf7, 0xf1]), Kind::Division);
        assert_eq!(kind(&[0xf7, 0x3c, 0x24]), Kind::Division);
        assert_eq!(kind(&[0xf2, 0x0f, 0x5e, 0xc1]), Kind::Division);
        assert_eq!(kind(&[0xc5, 0xfd, 0x51, 0xc1]), Kind::Division);
        // not rcx; jmp
        assert_eq!(kind(&[0x48, 0xf7, 0xd1]), Kind::Other);
        assert_eq!(kind(&[0xeb, 0]), Kind::Other);
    }

    /// vpgatherdq zmm0{k1}, [rax + ymm1*8], and something that is no instruction.
    #[test]
    fn what_cannot_be_followed() {
        assert_eq!(
            Instruction::decode(&[0x62, 0xf2, 0xfd, 0x49, 0x90, 0x04, 0xc8]),
            None
        );
        assert_eq!(Instruction::decode(&[0x06]), None);
        assert_eq!(Instruction::decode(&[]), None);
    }
}
