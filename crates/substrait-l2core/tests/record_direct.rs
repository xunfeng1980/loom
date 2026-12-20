#![cfg(feature = "jit")]

use prost::Message;
use substrait_l2core::{
    builder::{self, field, sort, PlanBuilder},
    proto::{sort_field::SortDirection, Plan},
    record::{
        record_field::Kind, record_input::Repeat, record_term::Kind as Term, RecordExpr,
        RecordField, RecordInput, RecordOp, RecordTerm,
    },
    Backend, Cell, HostCatalog, Program, RunLimits,
};

fn names(fields: &[RecordField]) -> Vec<String> {
    fields
        .iter()
        .filter(|field| !field.hidden && field.kind() != Kind::Group)
        .map(|field| field.name.clone())
        .collect()
}

fn program(layout: &RecordInput) -> Program {
    let plan = PlanBuilder::new().root(builder::record(layout).unwrap(), names(&layout.row));
    Program::load(&plan.encode_to_vec()).unwrap()
}

fn run(program: &Program, data: &[u8]) -> Vec<Vec<Cell>> {
    program
        .run(&HostCatalog::new().with_input(data), &RunLimits::default())
        .unwrap()
}

fn expr(terms: &[Term]) -> Option<RecordExpr> {
    Some(RecordExpr {
        terms: terms
            .iter()
            .map(|&kind| RecordTerm { kind: Some(kind) })
            .collect(),
    })
}

fn op(op: RecordOp) -> Term {
    Term::Op(op.into())
}

#[test]
fn every_integer_width_preserves_endianness_and_signedness() {
    use Kind::*;
    let kinds = [
        U1, S1, U2le, U2be, S2le, S2be, U4le, U4be, S4le, S4be, U8le, U8be, S8le, S8be,
    ];
    let labels = [
        "u1", "s1", "u2le", "u2be", "s2le", "s2be", "u4le", "u4be", "s4le", "s4be", "u8le", "u8be",
        "s8le", "s8be",
    ];
    let layout = RecordInput {
        row: kinds
            .iter()
            .zip(labels)
            .map(|(&kind, name)| RecordField {
                name: name.into(),
                kind: kind.into(),
                ..Default::default()
            })
            .collect(),
        repeat: Repeat::Eos.into(),
        ..Default::default()
    };
    let mut data = vec![255, 128];
    data.extend(0xfedcu16.to_le_bytes());
    data.extend(0x1234u16.to_be_bytes());
    data.extend((-32767i16).to_le_bytes());
    data.extend((-12345i16).to_be_bytes());
    data.extend(0x87654321u32.to_le_bytes());
    data.extend(0x89abcdefu32.to_be_bytes());
    data.extend(i32::MIN.to_le_bytes());
    data.extend((-2_000_000_001i32).to_be_bytes());
    let u8le_offset = data.len();
    data.extend((i64::MAX as u64).to_le_bytes());
    let u8be_offset = data.len();
    data.extend(0x0123456789abcdefu64.to_be_bytes());
    data.extend(i64::MIN.to_le_bytes());
    data.extend((-1_234_567_891i64).to_be_bytes());
    assert_eq!(data.len(), 58);

    let program = program(&layout);
    assert_eq!(
        run(&program, &data),
        [[
            Cell::Int(255),
            Cell::Int(-128),
            Cell::Int(0xfedc),
            Cell::Int(0x1234),
            Cell::Int(-32767),
            Cell::Int(-12345),
            Cell::Int(0x87654321),
            Cell::Int(0x89abcdef),
            Cell::Int(i32::MIN.into()),
            Cell::Int(-2_000_000_001),
            Cell::Int(i64::MAX),
            Cell::Int(0x0123456789abcdef),
            Cell::Int(i64::MIN),
            Cell::Int(-1_234_567_891),
        ]]
    );

    for (offset, label) in [(u8le_offset + 7, "u8le"), (u8be_offset, "u8be")] {
        let mut overflow = data.clone();
        overflow[offset] |= 0x80;
        let error = program
            .run(
                &HostCatalog::new().with_input(overflow),
                &RunLimits::default(),
            )
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(&format!("field {label}: unsigned value exceeds i64")),
            "{error}"
        );
    }
}

#[test]
fn hidden_group_fields_are_checked_and_charge_exact_steps() {
    let layout = RecordInput {
        repeat: Repeat::Eos.into(),
        row: vec![
            RecordField {
                name: "group".into(),
                kind: Kind::Group.into(),
                hidden: true,
                children: 2,
                ..Default::default()
            },
            RecordField {
                name: "tag".into(),
                kind: Kind::U8be.into(),
                hidden: true,
                valid: expr(&[op(RecordOp::Current), Term::Integer(1), op(RecordOp::Le)]),
                ..Default::default()
            },
            RecordField {
                name: "n".into(),
                kind: Kind::U1.into(),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let plan = PlanBuilder::new().root(builder::record(&layout).unwrap(), vec!["n".into()]);
    let program = Program::load(&plan.encode_to_vec()).unwrap();
    let mut data = [0u8; 18];
    data[8] = 4;
    data[16] = 1;
    data[17] = 8;
    let catalog = HostCatalog::new().with_input(data);
    let bound = program.bind(&catalog).unwrap();
    let usage = bound.usage_upper(Backend::Jit).unwrap();
    assert_eq!(usage.steps, 12);
    assert_eq!(
        bound
            .run_with_backend(
                Backend::Jit,
                &RunLimits {
                    max_steps: 11,
                    ..RunLimits::default()
                },
            )
            .unwrap_err()
            .code(),
        "step_budget"
    );
    assert_eq!(
        bound
            .run_with_backend(
                Backend::Jit,
                &RunLimits {
                    max_steps: 12,
                    ..RunLimits::default()
                },
            )
            .unwrap()
            .rows,
        [[Cell::Int(4)], [Cell::Int(8)]]
    );

    for (tag, reason) in [
        (2u64, "record validation failed"),
        (u64::MAX, "unsigned value exceeds i64"),
    ] {
        data[9..17].copy_from_slice(&tag.to_be_bytes());
        let error = program
            .run(&HostCatalog::new().with_input(data), &RunLimits::default())
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(&format!("record 1 field tag: {reason}")),
            "{error}"
        );
    }
}

#[test]
fn required_bigint_sort_uses_the_full_signed_domain() {
    let layout = RecordInput {
        row: vec![
            RecordField {
                name: "timestamp".into(),
                kind: Kind::S8le.into(),
                ..Default::default()
            },
            RecordField {
                name: "temperature".into(),
                kind: Kind::S2le.into(),
                ..Default::default()
            },
        ],
        repeat: Repeat::Eos.into(),
        ..Default::default()
    };
    let read = builder::record(&layout).unwrap();
    let plan = PlanBuilder::new().root(
        sort(read, vec![(field(0), SortDirection::AscNullsLast)]),
        vec!["timestamp".into(), "temperature".into()],
    );
    let program = Program::load(&plan.encode_to_vec()).unwrap();
    let data = [i64::MAX, i64::MIN, 0]
        .into_iter()
        .zip([-100i16, 0, 20])
        .flat_map(|(timestamp, temperature)| {
            timestamp
                .to_le_bytes()
                .into_iter()
                .chain(temperature.to_le_bytes())
        })
        .collect::<Vec<_>>();
    assert_eq!(
        run(&program, &data),
        [
            [Cell::Int(i64::MIN), Cell::Int(0)],
            [Cell::Int(0), Cell::Int(20)],
            [Cell::Int(i64::MAX), Cell::Int(-100)],
        ]
    );
}

#[test]
fn unsupported_record_outputs_fail_without_auto_fallback() {
    let layout = RecordInput {
        row: vec![RecordField {
            name: "x".into(),
            kind: Kind::F4le.into(),
            ..Default::default()
        }],
        repeat: Repeat::Eos.into(),
        ..Default::default()
    };
    let plan: Plan = PlanBuilder::new().root(builder::record(&layout).unwrap(), vec!["x".into()]);
    let program = Program::load(&plan.encode_to_vec()).unwrap();
    let catalog = HostCatalog::new().with_input(1.0f32.to_le_bytes());
    for backend in [Backend::Jit, Backend::Auto, Backend::Interpreter] {
        let error = program
            .run_with_backend(&catalog, backend, &RunLimits::default())
            .unwrap_err();
        assert_eq!(error.code(), "backend_unavailable", "{backend:?}: {error}");
    }
}
