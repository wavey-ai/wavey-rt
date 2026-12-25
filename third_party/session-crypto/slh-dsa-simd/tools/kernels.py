#!/usr/bin/env python3
"""The compiled kernels of SHA-256 for x86-64: no jump and no address in them depends
on what is in memory or in the vector registers, where the secrets are.

    tools/kernels.py            of an optimised build, which it makes first
    tools/kernels.py FILE.s     of this assembly code (AT&T syntax)

Valgrind lacks SHA-NI and AVX-512, and tests/memcheck.rs sees other instructions in
their place. This reads the real ones. A kernel gets its pointers and the number of
steps in general registers. What is loaded into such a register from memory counts as
secret, and so does what is computed with it. It is an error if a jump or an address
is made from that, if anything goes from a vector register to a general one or to the
flags, and if another function is called.

If the whole program is compiled for one processor (-C target-cpu), the kernels become
parts of other functions, and there is nothing here to look at.
"""
import os
import pathlib
import re
import shutil
import subprocess
import sys

KERNELS = {("Avx512", "chain"), ("Avx512", "compress"),
           ("Avx2", "chain"), ("Avx2", "compress"),
           ("ShaNi", "chain"), ("ShaNi", "compress"), ("ShaNi", "compress_one")}
NAME = re.compile(r"(Avx512|Avx2|ShaNi).*?(compress_one|compress|chain)5inner")
VECTOR = re.compile(r"%([xyz]mm\d+|k[0-7])")
VECTOR_TO_FLAGS = re.compile(r"v?ptest|vtestp|v?u?comis|v?pcmp[ei]str|k(or)?test")
USES_FLAGS = re.compile(r"cmov|set|adc|sbb|rc[lr]")
KEEPS_FLAGS = re.compile(r"mov|lea|push|pop|cmov|set|not")
ONLY_READS = re.compile(r"(cmp|test|bt)[bwlq]?$|push")


def general(text):
    """The general registers that are named, each by one name for all its widths."""
    found = set()
    for r in re.findall(r"%(\w+)", text):
        if m := (re.fullmatch(r"[er]?([abcd])[xlh]", r)
                 or re.fullmatch(r"[er]?(si|di|bp|sp)l?", r)
                 or re.fullmatch(r"(r\d+)[bwd]?", r)):
            found.add(m[1])
    return found


def step(line, secret):
    """What is wrong with an instruction, given which registers are secret, "flags" for
    the flags; and changes that set to what is secret after it."""
    name, _, rest = line.partition("\t")
    operands = re.split(r",\s*(?![^(]*\))", rest) if rest else []
    memory = [o for o in operands if "(" in o]
    registers = [general(o) for o in operands if o not in memory]
    wrong = []
    if any(general(o) & secret for o in memory):
        wrong.append("address")
    if name.startswith("call") or name.startswith("j") and not rest.startswith(".L"):
        wrong.append("another function")
    if name.startswith("j"):
        if name != "jmp" and "flags" in secret:
            wrong.append("jump")
        return wrong
    if VECTOR_TO_FLAGS.match(name):
        wrong.append("vector to flags")
    if not operands or name.startswith(("nop", "ret", "prefetch")):
        return wrong
    to = general(operands[-1]) if operands[-1] not in memory else set()
    if VECTOR.search(rest):
        return wrong + ["vector to general"] * bool(to)
    moves = name.startswith(("mov", "lea", "pop"))
    read = set().union(*(registers[:-1] if moves and to else registers))
    if name.startswith("xor") and operands[0] == operands[-1]:
        read = set()
    made_from_secret = (bool(memory) and not name.startswith("lea")
                        or name.startswith("pop") or bool(read & secret)
                        or bool(USES_FLAGS.match(name)) and "flags" in secret)
    if not ONLY_READS.match(name):
        # Of a register only the lower part of which is written the rest stays.
        whole = re.search(r"%([er]\w[\wip]|r\d+d?)$", operands[-1])
        secret -= to if whole else set()
        secret |= to if made_from_secret else set()
    if not KEEPS_FLAGS.match(name):
        secret.discard("flags")
        secret |= {"flags"} if made_from_secret else set()
    return wrong


def problems(code):
    """What is wrong with a kernel, a list of labels and instructions."""
    at, wrong, before = {}, set(), None
    # What is secret at a label is what was secret at any of the jumps to it.
    while at != before:
        before = {label: set(secret) for label, secret in at.items()}
        secret = set()
        for line in code:
            if line.endswith(":"):
                at.setdefault(line[:-1], set()).update(secret)
                secret = set(at[line[:-1]])
                continue
            wrong |= {f"{what}: {line}" for what in step(line, secret)}
            if line.startswith("j"):
                at.setdefault(line.split("\t")[1], set()).update(secret)
            if line.startswith(("jmp", "ret")):
                secret = set()
    return sorted(wrong)


def assembly():
    root = pathlib.Path(__file__).resolve().parents[2]
    target = pathlib.Path(os.environ.get("CARGO_TARGET_DIR", root / "target")) / "kernels"
    shutil.rmtree(target, ignore_errors=True)
    subprocess.run(["cargo", "rustc", "--quiet", "--release", "--package", "slh-dsa-simd",
                    "--lib", "--", "--emit", "asm", "-C", "lto=off", "-C", "codegen-units=1",
                    "-C", "debuginfo=0"],
                   cwd=root, env={**os.environ, "CARGO_TARGET_DIR": str(target)}, check=True)
    [file] = target.rglob("slh_dsa_simd*.s")
    return file


def main():
    file = pathlib.Path(sys.argv[1]) if len(sys.argv) > 1 else assembly()
    kernels, code = {}, None
    for line in file.read_text().splitlines():
        line = line.split("#")[0].rstrip()
        if re.match(r"[^\s.].*:$", line):
            name = NAME.search(line)
            code = kernels.setdefault(name.groups(), []) if name else None
        elif code is not None and re.match(r"\t[a-z]|\.L.*:$", line):
            code.append(line.strip())
    if set(kernels) != KERNELS:
        sys.exit(f"{file}: the kernels are {sorted(kernels)}, not {sorted(KERNELS)}")
    failed = False
    for name, code in sorted(kernels.items()):
        wrong = problems(code)
        failed |= bool(wrong)
        jumps = sum(line.startswith("j") for line in code)
        labels = sum(line.endswith(":") for line in code)
        print(f"{'WRONG' if wrong else 'ok':5} {name[0]:6} {name[1]:12} "
              f"{len(code) - labels:4} instructions, {jumps} jumps")
        for line in wrong[:10]:
            print("      ", line)
    sys.exit(failed)


main()
