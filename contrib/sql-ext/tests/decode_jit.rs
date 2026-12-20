#![cfg(feature = "jit")]

use anyhow::Result;
use loom_sql::{distribution::Program, Cell, DecodeKernel, Limits};
use loom_substrait_scan::program::{self, Op};
use prost::Message;
use substrait_prost::Plan;

fn reference(first: &[Op], next: &[Op], input: &[u8]) -> Result<Vec<i32>> {
    let mut cursor = 0;
    let mut previous = 0;
    let mut values = Vec::new();
    while cursor < input.len() {
        let ops = if values.is_empty() { first } else { next };
        let mut stack: Vec<i32> = Vec::new();
        for op in ops {
            let value = match op {
                Op::ReadI8 => {
                    let value = i32::from(input[cursor] as i8);
                    cursor += 1;
                    value
                }
                Op::ReadU8 => {
                    let value = i32::from(input[cursor]);
                    cursor += 1;
                    value
                }
                Op::ReadI16Le => {
                    let value =
                        i32::from(i16::from_le_bytes(input[cursor..cursor + 2].try_into()?));
                    cursor += 2;
                    value
                }
                Op::ReadI32Le => {
                    let value = i32::from_le_bytes(input[cursor..cursor + 4].try_into()?);
                    cursor += 4;
                    value
                }
                Op::Previous => previous,
                Op::Add | Op::Sub | Op::Xor => {
                    let rhs = stack.pop().unwrap();
                    let lhs = stack.pop().unwrap();
                    match op {
                        Op::Add => lhs.checked_add(rhs).unwrap(),
                        Op::Sub => lhs.checked_sub(rhs).unwrap(),
                        Op::Xor => lhs ^ rhs,
                        _ => unreachable!(),
                    }
                }
                Op::Invalid => unreachable!(),
            };
            stack.push(value);
        }
        assert_eq!(stack.len(), 1);
        previous = stack[0];
        values.push(previous);
    }
    Ok(values)
}

fn pinned(data: &[u8], first: &[Op], next: &[Op]) -> Result<Vec<u8>> {
    program::encode(data, first, next).map_err(anyhow::Error::msg)
}

fn compare_windows(kernel: &DecodeKernel, expected: &[i32]) -> Result<bool> {
    assert_eq!(kernel.rows(), expected.len() as u64);
    let mut row = 0;
    let mut previous = 0;
    let mut hit = false;
    for count in [1, 2, 3, 1, 4, 2, 1, 5].into_iter().cycle() {
        if row == expected.len() {
            break;
        }
        let count = count.min(expected.len() - row);
        let mut output = vec![0; count];
        hit = kernel.read(row as u64, previous, &mut output)?;
        assert_eq!(output, expected[row..row + count]);
        previous = output[count - 1];
        row += count;
    }
    Ok(hit)
}

#[test]
fn multi_read_and_all_arithmetic_match_portable_execution_across_windows() -> Result<()> {
    use Op::*;
    let first = [ReadI8, ReadU8, ReadI16Le, Add, Add];
    let next = [Previous, ReadI16Le, ReadU8, Add, ReadI8, Sub, Xor];
    let data = [
        0xfb, 5, 2, 0, // seed: -5 + (5 + 2) = 2
        1, 0, 2, 0xff, // previous ^ ((1 + 2) - -1) = 6
        3, 0, 4, 1, // 6 ^ ((3 + 4) - 1) = 0
        0xfe, 0xff, 7, 2, // 0 ^ ((-2 + 7) - 2) = 3
        2, 0, 1, 0, // 3 ^ ((2 + 1) - 0) = 0
    ];
    let expected = reference(&first, &next, &data)?;
    assert_eq!(expected, [2, 6, 0, 3, 0]);

    let template = Plan::decode(&include_bytes!("fixtures/analyze.substrait")[..])?;
    let encoded = program::encode_input(&first, &next).map_err(anyhow::Error::msg)?;
    let mut input = Plan::decode(encoded.as_slice())?;
    input.version = template.version;
    input.execution_behavior = template.execution_behavior;
    let portable = Program::load(&input.encode_to_vec())?;
    let execution = portable.run(Some(&data), &Limits::default())?;
    assert_eq!(
        execution,
        expected
            .iter()
            .map(|&value| vec![Cell::Int(i64::from(value))])
            .collect::<Vec<_>>()
    );

    let kernel = DecodeKernel::lower(&pinned(&data, &first, &next)?, &data)?;
    assert!(compare_windows(&kernel, &expected)?);

    for limits in [
        Limits {
            max_steps: expected.len() - 1,
            ..Limits::default()
        },
        Limits {
            max_cells: 1,
            ..Limits::default()
        },
        Limits {
            max_bytes: 1,
            ..Limits::default()
        },
    ] {
        assert!(portable.run(Some(&data), &limits).is_err());
    }
    Ok(())
}

#[test]
fn every_read_width_and_seed_only_rows_are_differential() -> Result<()> {
    use Op::*;
    for (first, next, data, width) in [
        (vec![ReadI8], vec![ReadI8], vec![0x80, 0x7f], 1),
        (vec![ReadU8], vec![ReadU8], vec![0, 0xff], 1),
        (
            vec![ReadI16Le],
            vec![ReadI16Le],
            vec![0, 0x80, 0xff, 0x7f],
            2,
        ),
        (
            vec![ReadI32Le],
            vec![Previous, ReadI32Le, Xor],
            [i32::MIN.to_le_bytes(), 7i32.to_le_bytes()].concat(),
            4,
        ),
    ] {
        let expected = reference(&first, &next, &data)?;
        let kernel = DecodeKernel::lower(&pinned(&data, &first, &next)?, &data)?;
        compare_windows(&kernel, &expected)?;
        let seed = DecodeKernel::lower(&pinned(&data[..width], &first, &next)?, &data[..width])?;
        compare_windows(&seed, &expected[..1])?;
    }
    Ok(())
}

#[test]
fn digest_identity_cache_identity_and_window_limits_hold() -> Result<()> {
    use Op::*;
    let first = [ReadI32Le];
    let next = [Previous, ReadI16Le, ReadU8, Xor, Add];
    let data = [10, 0, 0, 0, 1, 0, 2, 2, 0, 1];
    let plan = pinned(&data, &first, &next)?;
    let mut changed = data;
    changed[4] = 3;
    assert!(DecodeKernel::lower(&plan, &changed)
        .err()
        .unwrap()
        .to_string()
        .contains("digest mismatch"));
    assert!(DecodeKernel::lower(&plan, &data[..data.len() - 1]).is_err());

    let kernel = DecodeKernel::lower(&plan, &data)?;
    let expected = reference(&first, &next, &data)?;
    let mut first_row = [0];
    assert!(!kernel.read(0, 0, &mut first_row)?);
    assert_eq!(first_row, [expected[0]]);
    assert!(compare_windows(&kernel, &expected)?);
    let other = [20, 0, 0, 0, 1, 0, 2, 2, 0, 1];
    let second = DecodeKernel::lower(&pinned(&other, &first, &next)?, &other)?;
    let mut other_row = [0];
    assert!(second.read(0, 0, &mut other_row)?);
    assert_eq!(other_row, [20]);
    assert!(compare_windows(
        &second,
        &reference(&first, &next, &other)?
    )?);

    for (row, count) in [(0, 0), (kernel.rows(), 1), (kernel.rows() - 1, 2)] {
        let mut output = vec![0; count];
        assert!(kernel.read(row, 0, &mut output).is_err());
    }
    Ok(())
}

#[test]
fn add_and_subtract_overflow_never_wrap() -> Result<()> {
    use Op::*;
    for (first, next, data) in [
        (
            vec![ReadI32Le],
            vec![Previous, ReadI8, Add],
            [i32::MAX.to_le_bytes().as_slice(), &[1]].concat(),
        ),
        (
            vec![ReadI32Le],
            vec![Previous, ReadU8, Sub],
            [i32::MIN.to_le_bytes().as_slice(), &[1]].concat(),
        ),
        (
            vec![ReadI32Le, ReadU8, Add],
            vec![Previous, ReadU8, Add],
            [i32::MAX.to_le_bytes().as_slice(), &[1]].concat(),
        ),
    ] {
        let kernel = DecodeKernel::lower(&pinned(&data, &first, &next)?, &data)?;
        let mut output = vec![0; kernel.rows() as usize];
        assert!(kernel
            .read(0, 0, &mut output)
            .unwrap_err()
            .to_string()
            .contains("overflow"));
    }
    Ok(())
}
