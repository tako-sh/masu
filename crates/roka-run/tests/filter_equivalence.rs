//! Compare seccomp actions for every input, including non-native ABIs.
use std::{
    fmt::Write as _,
    io::Write as _,
    process::{Command, Stdio},
};

const LOAD: u32 = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
const AND: u32 = libc::BPF_ALU | libc::BPF_AND | libc::BPF_K;
const EQ: u32 = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
const GT: u32 = libc::BPF_JMP | libc::BPF_JGT | libc::BPF_K;
const GE: u32 = libc::BPF_JMP | libc::BPF_JGE | libc::BPF_K;
const RET: u32 = libc::BPF_RET | libc::BPF_K;
const DATA_SIZE: usize = size_of::<libc::seccomp_data>();

fn encode(smt: &mut String, name: &str, program: &[u8]) {
    let (instructions, remainder) = program.as_chunks::<8>();
    assert!(
        !instructions.is_empty() && remainder.is_empty(),
        "invalid BPF size"
    );

    // Each function returns the final action given the accumulator at this
    // instruction. All jumps go forward, so define the destinations first.
    for (pc, &[lo, hi, yes, no, a, b, c, d]) in instructions.iter().enumerate().rev() {
        let opcode = u32::from(u16::from_ne_bytes([lo, hi]));
        let k = u32::from_ne_bytes([a, b, c, d]);
        let next = |skip: u8| {
            let target = pc + 1 + usize::from(skip);
            assert!(
                target < instructions.len(),
                "invalid target {target} at {name}[{pc}]"
            );
            format!("{name}_{target}")
        };
        let branch = |op: &str| {
            format!(
                "(ite ({op} acc #x{k:08x}) ({} acc) ({} acc))",
                next(yes),
                next(no)
            )
        };
        let action = match opcode {
            LOAD => {
                assert!(
                    k.is_multiple_of(4) && (k as usize) < DATA_SIZE,
                    "invalid load at offset {k}"
                );
                format!("({} word{k})", next(0))
            }
            AND => format!("({} (bvand acc #x{k:08x}))", next(0)),
            RET => format!("#x{k:08x}"),
            EQ => branch("="),
            GT => branch("bvugt"),
            GE => branch("bvuge"),
            _ => panic!("unsupported opcode {opcode:#x} at {name}[{pc}]"),
        };
        writeln!(
            smt,
            "(define-fun {name}_{pc} ((acc (_ BitVec 32))) (_ BitVec 32) {action})"
        )
        .unwrap();
    }
}

fn equivalent(original: &[u8], optimized: &[u8]) -> bool {
    let mut smt = String::from("(set-logic QF_BV)\n(set-option :timeout 30000)\n");
    for offset in (0..DATA_SIZE).step_by(4) {
        writeln!(smt, "(declare-const word{offset} (_ BitVec 32))").unwrap();
    }
    encode(&mut smt, "original", original);
    encode(&mut smt, "optimized", optimized);
    smt.push_str(
        "(assert (distinct (original_0 #x00000000) (optimized_0 #x00000000)))\n(check-sat)\n",
    );

    let mut solver = Command::new("z3")
        .args(["-in", "-T:60"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("install z3 to verify seccomp filters");
    solver
        .stdin
        .as_mut()
        .unwrap()
        .write_all(smt.as_bytes())
        .unwrap();
    let output = solver.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    match (output.status.success(), stdout.trim()) {
        (true, "unsat") => true,
        (true, "sat") => false,
        _ => panic!(
            "inconclusive Z3 result ({}): {stdout}{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ),
    }
}

#[test]
#[ignore = "requires the Z3 command-line solver"]
fn optimized_filter_matches_libseccomp() {
    let original = include_bytes!(concat!(env!("OUT_DIR"), "/original.bpf"));
    let optimized = include_bytes!(concat!(env!("OUT_DIR"), "/filter.bpf"));
    assert!(equivalent(original, optimized), "seccomp filters disagree");
}

#[test]
#[ignore = "requires the Z3 command-line solver"]
fn detects_different_actions() {
    // A difference only when the final word has its high bit set.
    let conditional = [
        0x20, 0, 0, 0, 60, 0, 0, 0, // load word at byte 60
        0x35, 0, 0, 1, 0, 0, 0, 128, // jump if >= 0x80000000
        0x06, 0, 0, 0, 1, 0, 0, 0, // return 1
        0x06, 0, 0, 0, 0, 0, 0, 0, // return 0
    ];
    assert!(!equivalent(&conditional, &conditional[24..]));
}
