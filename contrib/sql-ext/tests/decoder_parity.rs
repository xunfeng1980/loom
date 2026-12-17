#![cfg(feature = "frontend")]

use loom_sql::{
    distribution::{compile_with_schema, kaitai::compile, Capability, HostPolicy, Program},
    Backend,
    Cell::Int,
    Limits,
};
use loom_substrait_scan::{
    program,
    record::{
        self, record_field::Kind, record_input::Repeat, record_term, RecordExpr, RecordField,
        RecordInput, RecordOp, RecordTerm,
    },
};
use prost::Message;
use substrait_prost::Plan;

const PLAIN: &str = "meta: {id: samples}\nseq: [{id: n, type: s4le, repeat: eos}]";

fn with_option(option: &str) -> String {
    PLAIN.replace("repeat: eos", &format!("repeat: eos, {option}"))
}

#[test]
fn redundant_guards_produce_the_same_plan_and_execution_contract() {
    let guarded = with_option("valid: {expr: true}");
    for kind in ["s1", "u1", "s2le", "s4le"] {
        let bytes = compile(&PLAIN.replace("s4le", kind)).unwrap();
        assert_eq!(
            Plan::decode(&*bytes).unwrap().expected_type_urls,
            [program::INPUT_URL]
        );
        for source in [&guarded, &with_option("if: true, valid: {expr: '(true)'}")] {
            assert_eq!(compile(&source.replace("s4le", kind)).unwrap(), bytes);
        }
    }
    let sql = "SELECT min(n), sum(n) FROM samples WHERE n >= 0";
    assert_eq!(
        compile_with_schema(sql, PLAIN).unwrap(),
        compile_with_schema(sql, &guarded).unwrap()
    );
    let until = PLAIN.replace("repeat: eos", "repeat: until, repeat-until: _ == 0");
    assert_eq!(
        compile(&until).unwrap(),
        compile(&until.replace("repeat: until", "if: true, repeat: until")).unwrap()
    );

    let p = Program::load(&compile(&guarded).unwrap()).unwrap();
    let policy = HostPolicy::only(&["decode"]).unwrap().reject_nullable();
    let data = [i32::MIN.to_le_bytes(), 7i32.to_le_bytes()].concat();
    let exact = Limits {
        max_steps: 2,
        max_cells: 2,
        ..Limits::default()
    };
    for backend in [
        Backend::Interpreter,
        #[cfg(feature = "jit")]
        Backend::Jit,
        #[cfg(all(feature = "jit", feature = "duckdb"))]
        Backend::DuckDb,
    ] {
        let prepared = p.prepare(backend).unwrap();
        let run = |input, limits: &Limits| prepared.run_authorized(input, limits, &policy);
        let first = run(Some(&data), &exact).unwrap();
        assert_eq!(first.backend, backend);
        assert_eq!(first.rows, [[Int(i32::MIN.into())], [Int(7)]]);
        for input in [None, Some(&[][..]), Some(&data[..3]), Some(&data[..7])] {
            assert!(run(input, &exact).is_err(), "{backend:?}: {input:?}");
        }
        for limits in [
            Limits {
                max_steps: 1,
                ..exact
            },
            Limits {
                max_cells: 1,
                ..exact
            },
            Limits {
                max_bytes: 1,
                ..exact
            },
        ] {
            assert!(
                run(Some(&data), &limits).is_err(),
                "{backend:?}: {limits:?}"
            );
        }
        assert!(prepared
            .run_authorized(Some(&data), &exact, &HostPolicy::default())
            .is_err());
        assert_eq!(run(Some(&data[4..]), &exact).unwrap().rows, [[Int(7)]]);
    }
}

#[test]
fn previously_distributed_record_and_fold_agree_on_complete_input() {
    // Build the pre-normalization RecordInput directly so this test exercises
    // both wire decoders even when the frontend always emits DecodeInput.
    let bytes = compile(PLAIN).unwrap();
    let fold = Program::load(&bytes).unwrap();
    let envelope = Plan::decode(&*bytes).unwrap();
    let layout = RecordInput {
        row: vec![RecordField {
            name: "n".into(),
            kind: Kind::S4le.into(),
            valid: Some(RecordExpr {
                terms: vec![RecordTerm {
                    kind: Some(record_term::Kind::Op(RecordOp::True.into())),
                }],
            }),
            ..Default::default()
        }],
        repeat: Repeat::Eos.into(),
        ..Default::default()
    };
    let mut plan = Plan::decode(&*record::encode(&layout).unwrap()).unwrap();
    plan.version = envelope.version;
    plan.execution_behavior = envelope.execution_behavior;
    let record = Program::load(&plan.encode_to_vec()).unwrap();
    let support = record.backend_capabilities();
    assert!(support.interp.supported());
    assert_eq!(support.jit.supported(), cfg!(feature = "jit"));
    assert!(!support.duckdb.supported());
    assert_eq!(fold.fallibility(), record.fallibility());
    assert_eq!(
        fold.requirements().capabilities,
        record.requirements().capabilities
    );

    let limits = Limits::default();
    let data = [(-42i32).to_le_bytes(), i32::MAX.to_le_bytes()].concat();
    for p in [&fold, &record] {
        assert!(p.run(None, &limits).is_err());
        for n in 0..=data.len() {
            let result = p.run(Some(&data[..n]), &limits);
            match n {
                4 => assert_eq!(result.unwrap(), [[Int(-42)]]),
                8 => assert_eq!(result.unwrap(), [[Int(-42)], [Int(i32::MAX.into())]]),
                _ => assert!(result.is_err(), "accepted {n} bytes"),
            }
        }
        assert_eq!(p.run(Some(&data[..4]), &limits).unwrap(), [[Int(-42)]]);
    }
    // The old plan still pays for its validation term on every row.
    let two_steps = Limits {
        max_steps: 2,
        ..limits
    };
    assert!(fold.run(Some(&data), &two_steps).is_ok());
    assert!(record.run(Some(&data), &two_steps).is_err());
}

#[test]
fn checked_sql_fails_the_whole_result_for_either_reader() {
    let sql = "SELECT n + 1 AS adjusted FROM samples";
    let limits = Limits::default();
    let data = [(-2i32).to_le_bytes(), i32::MAX.to_le_bytes()].concat();
    for (source, url) in [
        (PLAIN, program::INPUT_URL),
        (with_option("valid: {expr: _ == _}").as_str(), record::URL),
    ] {
        let bytes = compile_with_schema(sql, source).unwrap();
        assert_eq!(Plan::decode(&*bytes).unwrap().expected_type_urls, [url]);
        let p = Program::load(&bytes).unwrap();
        let error = p.run(Some(&data), &limits).unwrap_err();
        assert!(error.to_string().contains("INTEGER overflow"), "{error:#}");
        assert_eq!(p.run(Some(&data[..4]), &limits).unwrap(), [[Int(-1)]]);
    }
}

#[test]
fn expressions_keep_their_grants_and_errors() {
    let limits = Limits::default();
    let decode = HostPolicy::only(&["decode"]).unwrap();
    let zero = 0i32.to_le_bytes();
    let minus_one = (-1i32).to_le_bytes();
    let program = |expr: &str| {
        let source = with_option(&format!("valid: {{expr: '{expr}'}}"));
        Program::load(&compile(&source).unwrap()).unwrap()
    };
    let check = program("_ >= 0");
    assert!(decode.authorize(&check).is_err());
    assert!(check.run(Some(&minus_one), &limits).is_err());
    assert_eq!(check.run(Some(&zero), &limits).unwrap(), [[Int(0)]]);
    assert!(program("false").run(Some(&zero), &limits).is_err());
    let lazy = program("true or 1 / _ == 0");
    assert_eq!(
        lazy.requirements().capabilities,
        [
            Capability::Decode,
            Capability::Boolean,
            Capability::Compare,
            Capability::Arithmetic,
        ]
        .into()
    );
    assert!(decode.authorize(&lazy).is_err());
    assert_eq!(lazy.run(Some(&zero), &limits).unwrap(), [[Int(0)]]);
    let eager = program("1 / _ == 0 or true");
    let bad = [minus_one, zero].concat();
    let error = eager.run(Some(&bad), &limits).unwrap_err();
    assert!(error.to_string().contains("division by zero"), "{error:#}");
    assert_eq!(eager.run(Some(&minus_one), &limits).unwrap(), [[Int(-1)]]);
    for bad in [
        "if: false",
        "if: unknown",
        "if: 1",
        "if: _io.size >= 0",
        "valid: true",
        "valid: {expr: 1}",
        "valid: {expr: true or unknown == 0}",
    ] {
        assert!(compile(&with_option(bad)).is_err(), "{bad}");
    }
}

#[test]
fn explicit_zero_is_distinct_from_an_empty_eos_sequence() {
    let source =
        with_option("valid: {expr: true}").replace("repeat: eos", "repeat: expr, repeat-expr: 0");
    let count = Program::load(&compile(&source).unwrap()).unwrap();
    let limits = Limits::default();
    assert!(count.run(Some(&[]), &limits).unwrap().is_empty());
    assert!(count.run(None, &limits).is_err());
    assert!(count.run(Some(&[0; 4]), &limits).is_err());
}
