//! Each case crosses the Substrait Kernel boundary before Rust, Lean and K
//! compare the lowered program with independent expected read offsets.
use arrow_array::{Array, Int32Array};
use loom_ffi::{
    kloom_harness::{kloom_trace_for_program, KOracleOutcome},
    l2core_interp::{interpret_l2core, InputSlices},
};
use loom_ir_core::{
    full_verifier::{verify_l2_core, verify_l2_core_bytes},
    l2_core::{
        Capability, InputSliceCapability, L2CoreProgram, L2CoreStmt as S, L2DataType,
        OutputBuilderCapability, ResourceBudget, ScalarExpr as E, ScalarValue,
    },
    substrait::{decode_l2core_program, encode_l2core_program, read_table},
};
use prost::Message;
use std::{
    io::Write,
    process::{Command, Stdio},
};
use substrait_prost::{r#type as ty, Plan};

fn copy(offset: E) -> Vec<S> {
    vec![
        S::ReadInput {
            capability: "src".into(),
            offset,
            width: E::u64(4),
            bind: "value".into(),
        },
        S::AppendValue {
            builder: "out".into(),
            value: E::var("value"),
        },
    ]
}

fn range(index: &str, start: u64, end: u64, body: Vec<S>) -> Vec<S> {
    vec![S::ForRange {
        index: index.into(),
        start: E::u64(start),
        end: E::u64(end),
        body,
    }]
}

fn cursor(limit: u64, step: u64, offset: E) -> Vec<S> {
    vec![S::CursorLoop {
        cursor: "i".into(),
        limit: E::u64(limit),
        progress: E::Add(Box::new(E::var("i")), Box::new(E::u64(step))),
        body: copy(offset),
    }]
}

// Each case copies one i32 per read. None means verification must reject.
struct Case(&'static str, u64, u64, Vec<S>, Option<&'static [usize]>);

fn cases() -> Vec<Case> {
    let i = || E::var("i");
    let add = |x, n| E::Add(Box::new(x), Box::new(E::u64(n)));
    let mul = |x, n| E::Mul(Box::new(x), Box::new(E::u64(n)));
    let mut indirect = vec![S::LetScalar {
        name: "pos".into(),
        expr: mul(i(), 4),
    }];
    indirect.extend(copy(E::var("pos")));
    let nested = E::Add(Box::new(mul(i(), 8)), Box::new(mul(E::var("j"), 4)));
    vec![
        Case("first", 8, 1, copy(E::u64(0)), Some(&[0])),
        Case("last", 8, 1, copy(E::u64(4)), Some(&[4])),
        Case("onePast", 8, 1, copy(E::u64(5)), None),
        Case("absolute", 8, 1, copy(E::u64(32)), None),
        Case("overflow", 8, 1, copy(add(E::u64(u64::MAX), 1)), None),
        Case(
            "underflow",
            8,
            1,
            copy(E::Sub(Box::new(E::u64(0)), Box::new(E::u64(1)))),
            None,
        ),
        Case(
            "four",
            16,
            4,
            range("i", 0, 4, copy(mul(i(), 4))),
            Some(&[0, 4, 8, 12]),
        ),
        Case(
            "dynamicOob",
            16,
            4,
            range("i", 0, 4, copy(add(i(), 16))),
            None,
        ),
        Case("lastOob", 15, 4, range("i", 0, 4, copy(mul(i(), 4))), None),
        Case(
            "nonzero",
            16,
            2,
            range("i", 2, 4, copy(mul(i(), 4))),
            Some(&[8, 12]),
        ),
        Case("empty", 8, 1, range("i", 3, 3, copy(i())), Some(&[])),
        Case(
            "letBound",
            16,
            4,
            range("i", 0, 4, indirect),
            Some(&[0, 4, 8, 12]),
        ),
        Case(
            "nested",
            16,
            4,
            range("i", 0, 2, range("j", 0, 2, copy(nested.clone()))),
            Some(&[0, 4, 8, 12]),
        ),
        Case(
            "tooMany",
            16,
            3,
            range("i", 0, 2, range("j", 0, 2, copy(nested))),
            None,
        ),
        Case("stride", 8, 5, cursor(5, 2, i()), Some(&[0, 2, 4])),
        Case("strideOob", 7, 5, cursor(5, 2, i()), None),
        Case("noProgress", 8, 5, cursor(5, 0, i()), None),
    ]
}

// This emitter accepts just the corpus vocabulary. Missing translations
// must break the test rather than silently inserting a placeholder.
fn lean_expr(e: &E) -> String {
    match e {
        E::Const(ScalarValue::UInt64(n)) => format!("(u64 {n})"),
        E::Var(name) => format!("(.var {name:?})"),
        E::Add(a, b) | E::Mul(a, b) | E::Sub(a, b) => {
            let op = match e {
                E::Add(..) => "add",
                E::Mul(..) => "mul",
                _ => "sub",
            };
            format!("(.{op} {} {})", lean_expr(a), lean_expr(b))
        }
        _ => panic!("unmodeled expression {e:?}"),
    }
}

fn lean_body(stmts: &[S]) -> String {
    let code: Vec<_> = stmts
        .iter()
        .map(|s| match s {
            S::ReadInput {
                capability,
                offset,
                width,
                bind,
            } => format!(
                ".readInput {capability:?} {} {} {bind:?}",
                lean_expr(offset),
                lean_expr(width)
            ),
            S::AppendValue { builder, value } => {
                format!(".appendValue {builder:?} {}", lean_expr(value))
            }
            S::LetScalar { name, expr } => format!(".letScalar {name:?} {}", lean_expr(expr)),
            S::ForRange {
                index,
                start,
                end,
                body,
            } => format!(
                ".forRange {index:?} {} {} {}",
                lean_expr(start),
                lean_expr(end),
                lean_body(body)
            ),
            S::CursorLoop {
                cursor,
                limit,
                progress,
                body,
            } => format!(
                ".cursorLoop {cursor:?} {} {} {}",
                lean_expr(limit),
                lean_expr(progress),
                lean_body(body)
            ),
            _ => panic!("unmodeled statement {s:?}"),
        })
        .collect();
    format!("[{}]", code.join(", "))
}

// Obtain the public schema independently of the Kernel capability decoder.
// The corpus projects exactly one required Int32 field.
fn output_name(plan: &Plan) -> &str {
    let schema = read_table(plan).unwrap().base_schema.as_ref().unwrap();
    let [field] = schema.r#struct.as_ref().unwrap().types.as_slice() else {
        panic!("expected one output column")
    };
    let Some(ty::Kind::I32(t)) = &field.kind else {
        panic!("expected an i32 output")
    };
    assert_eq!(t.nullability, ty::Nullability::Required as i32);
    assert_eq!(schema.names, ["out"]);
    &schema.names[0]
}

fn lean_check(name: &str, p: &L2CoreProgram, field: &str, expected: Option<&[usize]>) -> String {
    let [Capability::InputSlice(input), Capability::OutputBuilder(output)] =
        p.capabilities.as_slice()
    else {
        unreachable!()
    };
    let b = &p.resource_budget;
    let mut text=format!("
def parity_{name} : Program := {{
  artifactVersion := 1, capabilities := [.inputSlice {:?} {} {}, .outputBuilder {:?} .int32 false {}],
  maxRows := {}, maxSteps := some {}, maxBuilderEvents := some {}, body := {} }}
",input.id,input.offset,input.length,output.id,output.max_events,b.max_rows,b.max_steps,b.max_builder_events,lean_body(&p.body));
    if let Some(offsets) = expected {
        text.push_str(&format!(
            "
theorem verified_{name} : Verified parity_{name} := by
  unfold Verified StaticVerified finite_bounds builder_events_typed no_ambient_authority
  native_decide
example : (execProgram parity_{name}).events.all
    (matchesSchema [({field:?}, .int32, false)]) = true :=
  accepted_kernel_output_safe parity_{name} _ verified_{name} rfl
example : (execProgram parity_{name}).reads.map (·.offset) = {offsets:?} ∧
          (execProgram parity_{name}).events.length = {} := by native_decide
",
            offsets.len()
        ));
    } else {
        text.push_str(&format!(
            "example : (execProgram parity_{name}).status = .failClosed := by native_decide\n"
        ));
    }
    text
}

#[test]
fn shared_read_and_loop_semantics() {
    let mode = std::env::var("LOOM_PARITY").unwrap_or_else(|_| "rust".into());
    assert!(matches!(mode.as_str(), "lean" | "k" | "rust"));
    let mut lean = String::new();
    for Case(name, len, rows, body, expected) in cases() {
        let source = L2CoreProgram {
            artifact_version: 1,
            required_features: vec![],
            optional_features: vec![],
            capabilities: vec![
                Capability::InputSlice(InputSliceCapability {
                    id: "src".into(),
                    offset: 32,
                    length: len,
                }),
                Capability::OutputBuilder(OutputBuilderCapability {
                    id: "out".into(),
                    arrow_type: L2DataType::Int32,
                    nullable: false,
                    max_events: rows,
                }),
            ],
            resource_budget: ResourceBudget::bounded_rows(rows),
            body,
        };
        let encoded = encode_l2core_program(&source);
        let plan = Plan::decode(encoded.as_slice()).unwrap();
        let field = output_name(&plan);
        let p = decode_l2core_program(&encoded).unwrap();
        assert_eq!(p, source, "{name}: changed during lowering");
        let bytes: Vec<_> = (0..len as u8).collect();
        let data = InputSlices::from([("src".to_owned(), bytes.as_slice())]);
        let report = verify_l2_core_bytes(&encoded);
        assert_eq!(
            report,
            verify_l2_core(&source),
            "{name}: verification drift"
        );
        assert_eq!(
            report.is_ok(),
            expected.is_some(),
            "{name} {:?}",
            report.diagnostics()
        );
        let actual = interpret_l2core(&p, &data);
        if let Some(offsets) = expected {
            let array = Int32Array::from(actual.unwrap()[0].data.clone());
            let values: Vec<_> = offsets
                .iter()
                .map(|&i| i32::from_le_bytes(bytes[i..i + 4].try_into().unwrap()))
                .collect();
            assert_eq!(array.null_count(), 0);
            assert_eq!(array.values().as_ref(), values, "{name}");
        } else {
            assert!(actual.is_err(), "{name} interpreter unexpectedly accepted");
        }
        if mode == "lean" {
            lean.push_str(&lean_check(name, &p, field, expected));
        }
        if mode == "k" {
            let KOracleOutcome::ProducedTrace(trace) = kloom_trace_for_program(&p).unwrap() else {
                panic!("{name} skipped K")
            };
            if let Some(offsets) = expected {
                let mut events = Vec::new();
                for &off in offsets {
                    events.push(format!("read:src:{off}:4:\"true\""));
                    events.push(format!("append-value:{field}:int32"));
                }
                events.push("terminal:finished".into());
                assert_eq!(trace, events, "{name}");
            } else {
                assert_eq!(
                    trace.last().map(String::as_str),
                    Some("terminal:failClosed"),
                    "{name} {trace:?}"
                );
            }
        }
        println!("{name} {mode} {expected:?}");
    }
    if mode == "lean" {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let model =
            std::fs::read_to_string(root.join("contrib/kloom/formal/LoomCore.lean")).unwrap();
        let mut child = Command::new("lean")
            .arg("--stdin")
            .current_dir(root)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        write!(child.stdin.take().unwrap(), "{model}\n{lean}").unwrap();
        assert!(
            child.wait().unwrap().success(),
            "Lean disagrees with corpus"
        );
    }
}
