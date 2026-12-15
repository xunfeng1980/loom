#![cfg(feature = "jit")]
use loom_ffi::{
    interp::physical::{
        Encoding::{self, *},
        VerifiedKernel,
    },
    jit::physical::duckdb::{BoundVectors, DuckDbCache, InlineString},
};
use std::{mem::MaybeUninit, rc::Rc};

fn bind(cache: &mut DuckDbCache, kind: Encoding, bytes: &[u8], rows: usize) -> BoundVectors {
    let kernel = cache.get(&VerifiedKernel::verify(kind).unwrap()).unwrap();
    // Deliberately unaligned relative to the file allocation.
    let raw = Rc::new([&[88u8][..], bytes].concat());
    kernel.bind(raw, 1..bytes.len() + 1, rows).unwrap()
}

#[test]
fn clipped_runs_restart_on_both_sides_of_boundaries() {
    let bytes: Vec<_> = [1_i32, 4097, 4100, 4103, -1, 73, 0, -11]
        .iter()
        .flat_map(|x| x.to_le_bytes())
        .collect();
    let column = bind(&mut DuckDbCache::default(), RunEnds, &bytes, 4103);
    for (start, n) in [
        (0, 1),
        (0, 2048),
        (2048, 2048),
        (4096, 7),
        (4097, 3),
        (4100, 3),
        (1, 4096),
        (4103, 0),
    ] {
        let mut out = vec![MaybeUninit::new(42); n + 2];
        column.integers(start, &mut out[1..n + 1]).unwrap();
        let values: Vec<_> = out
            .into_iter()
            .map(|x| unsafe { x.assume_init() })
            .collect();
        assert_eq!(values[0], 42);
        assert_eq!(values[n + 1], 42);
        for (i, &v) in values[1..n + 1].iter().enumerate() {
            assert_eq!(
                v,
                match start + i {
                    0 => -1,
                    1..=4096 => 73,
                    4097..=4099 => 0,
                    _ => -11,
                }
            );
        }
    }
    assert!(column.integers(4103, &mut [MaybeUninit::new(2)]).is_err());
    assert!(column.booleans(0, &mut []).is_err());
}

#[test]
fn boolean_slices_cover_unaligned_heads_tails_and_simd() {
    let mut bytes = vec![97];
    bytes.extend((0..48).map(|i| (i * 37 + 8) as u8));
    let column = bind(&mut DuckDbCache::default(), PackedStatus, &bytes, 384);
    for start in 0..16 {
        for n in (0..=150).chain([256, 257, 384 - start]) {
            let mut out = vec![MaybeUninit::new(9); n + 2];
            column.booleans(start, &mut out[1..=n]).unwrap();
            for (i, x) in out.into_iter().enumerate() {
                let row = (start + i).saturating_sub(1);
                let want = if i == 0 || i == n + 1 {
                    9
                } else {
                    (bytes[1 + row / 8] >> (row % 8)) & 1
                };
                assert_eq!(
                    unsafe { x.assume_init() },
                    want,
                    "start={start}, n={n}, i={i}"
                );
            }
        }
    }
    assert!(column.booleans(usize::MAX, &mut []).is_err());
}

#[test]
fn short_escaped_and_long_strings_can_share_a_chunk() {
    let codes: &[&[u8]] = &[
        &[0],
        &[1, 0],
        &[1, 1],
        &[1, 1, 0],
        &[255, b'!'],
        &[1, 255, b'?', 0],
        &[1],
        &[0, 255, b'+', 0],
    ];
    let expected: &[&[u8]] = &[
        b"abcd",
        b"12345678abcd",
        b"1234567812345678",
        b"1234567812345678abcd",
        b"!",
        b"12345678?abcd",
        b"12345678",
        b"abcd+abcd",
    ];
    let mut bytes = vec![0; 16];
    bytes[..4].copy_from_slice(&8u32.to_le_bytes());
    for i in 1..=3 {
        bytes.resize(bytes.len().next_multiple_of(8), 0);
        let start = bytes.len() as u32;
        bytes[i * 4..i * 4 + 4].copy_from_slice(&start.to_le_bytes());
        bytes.extend([2, 4, 8, 0, 0, 0, 0, 0]);
        // Nonzero unused bytes in symbol zero must not leak into padding.
        bytes.extend(b"abcdXXXX12345678");
        let mut size = 0u32;
        bytes.extend(size.to_le_bytes());
        for row in codes {
            size += row.len() as u32;
            bytes.extend(size.to_le_bytes());
        }
        bytes.extend(codes.concat());
    }
    let mut cache = DuckDbCache::default();
    let column = bind(&mut cache, Fsst3, &bytes, 8);
    let sentinel = InlineString {
        len: 9,
        bytes: [55; 12],
    };
    for col in 0..3 {
        for (start, n) in [(0, 8), (1, 4), (2, 2), (3, 1), (5, 3), (7, 1), (8, 0)] {
            let mut out = vec![MaybeUninit::new(sentinel); n + 2];
            let long = column.strings(col, start, &mut out[1..n + 1]).unwrap();
            assert_eq!(unsafe { out[0].assume_init() }, sentinel);
            assert_eq!(unsafe { out[n + 1].assume_init() }, sentinel);
            for (i, want) in expected[start..start + n].iter().enumerate() {
                let slot = unsafe { out[1 + i].assume_init() };
                if want.len() > 12 {
                    assert_eq!(slot.len, 0);
                    assert_eq!(long.iter().find(|p| p.0 == i).unwrap().1, *want);
                } else {
                    assert_eq!(slot.len as usize, want.len());
                    assert_eq!(&slot.bytes[..want.len()], *want);
                    assert!(slot.bytes[want.len()..].iter().all(|&b| b == 0));
                }
            }
        }
    }
    assert!(column.strings(3, 0, &mut []).is_err());
    let kernel = cache.get(&VerifiedKernel::verify(Fsst3).unwrap()).unwrap();
    let len = bytes.len();
    bytes[len - 1] = 255;
    assert!(kernel.bind(Rc::new(bytes), 0..len, 8).is_err());
    assert_eq!(cache.compilations(), 1);
}
