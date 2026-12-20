#![cfg(feature = "jit")]

use anyhow::Result;
use prost::Message;
use substrait_l2core::{
    builder::{self, PlanBuilder},
    program::Op,
    Backend, Cell, Execution, HostCatalog, Program, RunLimits, Stage,
};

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

fn decode_program(first: &[Op], next: &[Op]) -> Program {
    let plan = PlanBuilder::new().root(builder::decode(first, next).unwrap(), vec!["value".into()]);
    Program::load(&plan.encode_to_vec()).unwrap()
}

fn execute(program: &Program, data: &[u8], backend: Backend) -> Execution {
    program
        .run_with_backend(
            &HostCatalog::new().with_input(data),
            backend,
            &RunLimits::default(),
        )
        .unwrap()
}

fn cells(values: &[i32]) -> Vec<Vec<Cell>> {
    values
        .iter()
        .map(|&value| vec![Cell::Int(i64::from(value))])
        .collect()
}

#[test]
fn multi_width_reads_previous_and_arithmetic_match_an_independent_oracle() -> Result<()> {
    use Op::*;
    let first = [ReadI8, ReadU8, ReadI16Le, Add, Add];
    let next = [Previous, ReadI16Le, ReadU8, Add, ReadI8, Sub, Xor];
    let data = [
        0xfb, 5, 2, 0, 1, 0, 2, 0xff, 3, 0, 4, 1, 0xfe, 0xff, 7, 2, 2, 0, 1, 0,
    ];
    let expected = reference(&first, &next, &data)?;
    assert_eq!(expected, [2, 6, 0, 3, 0]);
    let program = decode_program(&first, &next);
    let execution = execute(&program, &data, Backend::Jit);
    assert_eq!(execution.backend, Backend::Jit);
    assert_eq!(execution.rows, cells(&expected));

    for (limits, code) in [
        (
            RunLimits {
                max_steps: expected.len() - 1,
                ..RunLimits::default()
            },
            "step_budget",
        ),
        (
            RunLimits {
                max_output_cells: 1,
                ..RunLimits::default()
            },
            "output_cell_budget",
        ),
        (
            RunLimits {
                max_output_bytes: 1,
                ..RunLimits::default()
            },
            "output_byte_budget",
        ),
        (
            RunLimits {
                max_input_bytes: data.len() - 1,
                ..RunLimits::default()
            },
            "input_budget",
        ),
    ] {
        for backend in [Backend::Jit, Backend::Auto] {
            let error = program
                .run_with_backend(
                    &HostCatalog::new().with_input(data.as_slice()),
                    backend,
                    &limits,
                )
                .unwrap_err();
            assert_eq!(error.code(), code, "{backend:?}: {error}");
            assert_eq!(error.stage(), Stage::ResourceLimit);
        }
    }
    Ok(())
}

#[test]
fn every_read_width_and_seed_only_input_execute_directly() -> Result<()> {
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
        let program = decode_program(&first, &next);
        let expected = reference(&first, &next, &data)?;
        assert_eq!(
            execute(&program, &data, Backend::Jit).rows,
            cells(&expected)
        );
        assert_eq!(
            execute(&program, &data[..width], Backend::Auto).rows,
            cells(&expected[..1])
        );
        assert!(program
            .run(
                &HostCatalog::new().with_input(&data[..width - 1]),
                &RunLimits::default(),
            )
            .is_err());
    }
    Ok(())
}

#[test]
fn plan_hash_and_native_cache_keep_plan_and_input_identities_separate() -> Result<()> {
    use Op::*;
    let first = [ReadI32Le];
    let next = [Previous, ReadI16Le, ReadU8, Xor, Add];
    let data = [10, 0, 0, 0, 1, 0, 2, 2, 0, 1];
    let program = decode_program(&first, &next);
    let expected_hash = blake3::hash(program.encoded());
    assert_eq!(program.hash(), &expected_hash);

    let cold = execute(&program, &data, Backend::Jit);
    assert_eq!(cold.cache_hit, Some(false));
    assert_eq!(cold.rows, cells(&reference(&first, &next, &data)?));

    let mut other = data;
    other[0] = 20;
    assert_eq!(program.hash(), &expected_hash);
    let warm = execute(&program, &other, Backend::Jit);
    assert_eq!(warm.cache_hit, Some(true));
    assert_eq!(warm.rows, cells(&reference(&first, &next, &other)?));
    assert_ne!(warm.rows, cold.rows);

    let changed_next = [Previous, ReadI16Le, ReadU8, Xor, Sub];
    let changed_program = decode_program(&first, &changed_next);
    assert_ne!(changed_program.hash(), program.hash());
    let changed_execution = execute(&changed_program, &data, Backend::Jit);
    assert_eq!(changed_execution.cache_hit, Some(false));
    assert_eq!(
        changed_execution.rows,
        cells(&reference(&first, &changed_next, &data)?)
    );
    assert!(program
        .run(
            &HostCatalog::new().with_input(&data[..data.len() - 1]),
            &RunLimits::default(),
        )
        .is_err());
    Ok(())
}

#[test]
fn add_and_subtract_overflow_never_wrap_or_fall_back() {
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
        let program = decode_program(&first, &next);
        for backend in [Backend::Jit, Backend::Auto] {
            let error = program
                .run_with_backend(
                    &HostCatalog::new().with_input(data.as_slice()),
                    backend,
                    &RunLimits::default(),
                )
                .unwrap_err();
            assert!(
                error.to_string().contains("overflow"),
                "{backend:?}: {error}"
            );
        }
    }
}
