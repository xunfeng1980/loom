use loom_ffi::interp::physical::{Encoding::*, Program};

fn check(program: Program<'_>, expected: &[u8]) {
    let n = program.output_len();
    assert_eq!(n, expected.len());
    let mut out = vec![0xa5; n + 16];
    assert!(program.interpret(&mut out[..n - 1]).is_err());
    program.interpret(&mut out).unwrap();
    assert_eq!(&out[..n], expected);
    assert_eq!(&out[n..], &[0xa5; 16]);
    #[cfg(feature = "jit")]
    {
        let kernel = loom_ffi::jit::physical::Compiled::compile(&program).unwrap();
        assert!(kernel.decode(&mut out[..n - 1]).is_err());
        out.fill(0xa5);
        kernel.decode(&mut out).unwrap();
        assert_eq!(&out[..n], expected);
        assert_eq!(&out[n..], &[0xa5; 16]);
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

#[cfg(feature = "jit")]
#[test]
fn cache_is_independent_of_run_layout_and_checks_every_binding() {
    use loom_ffi::{interp::physical::VerifiedKernel, jit::physical::KernelCache};
    let mut cache = KernelCache::default();
    for (encoded, rows, expected) in [
        (vec![2, 5], 2, vec![5, 5]),
        (vec![1, 3, 5, 1, -9, 8], 5, vec![1, -9, -9, 8, 8]),
        (vec![4, 8, 0, 7], 8, vec![0, 0, 0, 0, 7, 7, 7, 7]),
    ] {
        let verified = VerifiedKernel::verify(RunEnds).unwrap();
        let file = words(&encoded);
        let bound = verified.bind(&file, rows).unwrap();
        let mut out = vec![0; bound.output_len()];
        cache
            .get(&verified)
            .unwrap()
            .decode(&bound, &mut out)
            .unwrap();
        assert_eq!(out, words(&expected));
    }
    assert_eq!((cache.compilations(), cache.hits()), (1, 2));
    let verified = VerifiedKernel::verify(RunEnds).unwrap();
    let machine = cache.get(&verified).unwrap();
    assert!(verified.bind(&words(&[1, 1, 3, 4]), 2).is_err());
    let wrong = Program::prepare(PackedStatus, &[3, 0], 8).unwrap();
    assert!(machine.decode(&wrong, &mut [0; 32]).is_err());
}

#[cfg(feature = "jit")]
#[test]
fn packed_vector_loop_and_every_tail_match_scalar_on_unaligned_output() {
    use loom_ffi::{
        interp::physical::VerifiedKernel,
        jit::physical::{KernelCache, MachineCode},
    };
    let verified = VerifiedKernel::verify(PackedStatus).unwrap();
    let scalar = MachineCode::scalar(&verified).unwrap();
    let mut cache = KernelCache::default();
    for n in (1..=48).chain([63, 64, 257, 8193]) {
        let mut tag = (n << 1) | 1;
        let mut bytes = vec![];
        while tag >= 128 {
            bytes.push(tag as u8 | 128);
            tag >>= 7;
        }
        bytes.push(tag as u8);
        bytes.extend((0..n).map(|i| (i * 31 + n) as u8));
        let bound = verified.bind(&bytes, n * 8).unwrap();
        let mut out = vec![0xa5; 8 * n + 2];
        let mut expected = out.clone();
        scalar.decode(&bound, &mut expected[1..]).unwrap();
        cache
            .get(&verified)
            .unwrap()
            .decode(&bound, &mut out[1..])
            .unwrap();
        assert_eq!(out, expected, "groups={n}");
        assert_eq!((out[0], out[8 * n + 1]), (0xa5, 0xa5));
        bytes.pop();
        assert!(verified.bind(&bytes, n * 8).is_err());
    }
    assert_eq!((cache.compilations(), cache.hits()), (1, 51));
}

#[cfg(feature = "jit")]
#[test]
fn fsst_cache_rebinds_dictionary_offsets_and_output_capacity() {
    use loom_ffi::{interp::physical::VerifiedKernel, jit::physical::KernelCache};
    let template = VerifiedKernel::verify(Fsst3).unwrap();
    let mut cache = KernelCache::default();
    for (rows, width, count) in [(8, 1, 1), (16, 8, 9), (24, 4, 6)] {
        let mut raw = words(&[rows as i32, 0, 0, 0]);
        let mut expected = Vec::new();
        let mut last_code = 0;
        for col in 0..3 {
            raw.resize(raw.len().next_multiple_of(8), 0);
            let off = raw.len() as u32;
            raw[4 + 4 * col..8 + 4 * col].copy_from_slice(&off.to_le_bytes());
            raw.push(count as u8);
            raw.extend(vec![width as u8; count]);
            raw.resize(raw.len().next_multiple_of(8), 0);
            let byte = b'A' + col as u8;
            raw.extend(vec![byte; 8 * count]);
            expected.extend(vec![255; rows / 8]);
            for i in 0..=rows {
                raw.extend((i as u32).to_le_bytes());
                expected.extend(((i * width) as u32).to_le_bytes());
            }
            raw.extend(vec![(count - 1) as u8; rows]);
            last_code = raw.len() - 1;
            expected.extend(vec![byte; (rows - 1) * width + 8]);
            expected.extend(vec![0; (rows - 1) * (8 - width)]);
        }
        let machine = cache.get(&template).unwrap();
        let bound = template.bind(&raw, rows).unwrap();
        let mut actual = vec![0; bound.output_len()];
        machine.decode(&bound, &mut actual).unwrap();
        assert_eq!(actual, expected);
        raw[last_code] = 255;
        assert!(template.bind(&raw, rows).is_err());
    }
    assert_eq!((cache.compilations(), cache.hits()), (1, 2));
}
