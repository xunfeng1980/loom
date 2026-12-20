use loom_ffi::interp::physical::{Encoding::*, Program};

fn check(program: Program<'_>, expected: &[u8]) {
    let n = program.output_len();
    assert_eq!(n, expected.len());
    let mut out = vec![0xa5; n + 16];
    assert!(program.interpret(&mut out[..n - 1]).is_err());
    program.interpret(&mut out).unwrap();
    assert_eq!(&out[..n], expected);
    assert_eq!(&out[n..], &[0xa5; 16]);
    #[cfg(feature = "physical")]
    {
        let error = match loom_ffi::jit::physical::Compiled::compile(&program) {
            Ok(_) => panic!("experimental physical MLIR unexpectedly compiled"),
            Err(error) => error,
        };
        assert_eq!(error, loom_ffi::jit::physical::UNSUPPORTED);
    }
}

fn words(data: &[i32]) -> Vec<u8> {
    data.iter().flat_map(|x| x.to_le_bytes()).collect()
}

#[test]
fn run_end_and_packed_status() {
    check(
        Program::prepare(RunEnds, &words(&[1, 4, -2, 6]), 4).unwrap(),
        &words(&[-2, 6, 6, 6]),
    );
    check(
        Program::prepare(PackedStatus, &[3, 0x85], 8).unwrap(),
        b"FOFOOOOF",
    );
    for ends in [[1, 1], [2, 1], [0, 4], [1, 5], [1, 3]] {
        assert!(Program::prepare(RunEnds, &words(&[ends[0], ends[1], 2, 3]), 4).is_err());
    }
    for input in [&[2, 1][..], &[3], &[5, 1], &[3, 1, 1]] {
        assert!(Program::prepare(PackedStatus, input, 8).is_err());
    }
    assert!(Program::prepare(PackedStatus, &[3, 0], 7).is_err());
    assert!(Program::prepare(RunEnds, &[], 0).is_err());
}

#[test]
fn fsst_checks_symbols_escapes_and_column_boundaries() {
    let mut input = words(&[8, 0, 0, 0]);
    let mut expected = Vec::new();
    for col in 1..=3 {
        input.resize(input.len().next_multiple_of(8), 0);
        let start = input.len() as u32;
        input[4 * col..4 * col + 4].copy_from_slice(&start.to_le_bytes());
        input.extend([1, 2, 0, 0, 0, 0, 0, 0]);
        input.extend(b"ab\0\0\0\0\0\0");
        input.extend(words(&[0, 1, 3, 4, 5, 6, 7, 8, 9]));
        input.extend([0, 255, b'!', 0, 0, 0, 0, 0, 0]);
        expected.push(255);
        expected.extend(words(&[0, 2, 3, 5, 7, 9, 11, 13, 15]));
        let base = expected.len();
        expected.extend(b"ab!abababababab");
        expected.resize(base + 21, 0);
        expected.resize(base + 9 * 8, 0xa5);
    }
    check(Program::prepare(Fsst3, &input, 8).unwrap(), &expected);
    for len in 0..input.len() {
        assert!(Program::prepare(Fsst3, &input[..len], 8).is_err());
    }
    for (pos, value) in [
        (4, 8),
        (8, 16),
        (17, 9),
        (36, 0),
        (68, 1),
        (68, 255),
        (70, 255),
    ] {
        let mut invalid = input.clone();
        invalid[pos] = value;
        assert!(Program::prepare(Fsst3, &invalid, 8).is_err(), "pos={pos}");
    }
}

#[cfg(feature = "physical")]
#[test]
fn machine_code_cache_reports_unsupported_for_every_template() {
    use loom_ffi::{
        interp::physical::VerifiedKernel,
        jit::physical::{KernelCache, UNSUPPORTED},
    };
    for encoding in [RunEnds, PackedStatus, Fsst3] {
        let kernel = VerifiedKernel::verify(encoding).unwrap();
        let mut cache = KernelCache::default();
        match cache.get(&kernel) {
            Ok(_) => panic!("experimental physical MLIR unexpectedly compiled"),
            Err(error) => assert_eq!(error, UNSUPPORTED),
        }
        assert_eq!(cache.compilations(), 0);
    }
}
