//! Translate the typed physical kernel. Missing operands and unknown enum
//! numbers are errors; protobuf defaults must never select a valid opcode.
use super::{nullability, primitive, read_plan, wire as w, Plan};
use crate::l2_core::*;
use w::{
    binary::Op, capability::Kind as Cap, expr::Kind as Expr, statement::Kind as Stmt, DataType as D,
};

pub(super) fn plan(p: &L2CoreProgram) -> Plan {
    let b = &p.resource_budget;
    let kernel = w::Kernel {
        artifact_version: Some(p.artifact_version.into()),
        required_features: p.required_features.clone(),
        optional_features: p.optional_features.clone(),
        capabilities: p.capabilities.iter().map(encode_cap).collect(),
        budget: Some(w::Budget {
            max_steps: b.max_steps,
            max_input_bytes_read: b.max_input_bytes_read,
            max_scratch_bytes: b.max_scratch_bytes,
            max_builder_events: b.max_builder_events,
            max_rows: b.max_rows,
            max_constraint_count: b.max_constraint_count,
        }),
        body: encode_body(&p.body),
    };
    let fields = p.capabilities.iter().filter_map(|cap| match cap {
        Capability::OutputBuilder(b) => Some((
            output_name(&b.id).to_owned(),
            primitive(output_type(&b.arrow_type), nullability(b.nullable)),
        )),
        _ => None,
    });
    read_plan(
        fields,
        prost::Message::encode_to_vec(&kernel),
        "loom".into(),
        super::KERNEL,
    )
}

pub(super) fn lower(k: w::Kernel) -> Result<L2CoreProgram, String> {
    let b = k.budget.ok_or("missing resource budget")?;
    Ok(L2CoreProgram {
        artifact_version: u16::try_from(k.artifact_version.ok_or("missing artifact version")?)
            .map_err(|_| "artifact version overflow")?,
        required_features: k.required_features,
        optional_features: k.optional_features,
        capabilities: k
            .capabilities
            .into_iter()
            .map(decode_cap)
            .collect::<Result<_, _>>()?,
        resource_budget: ResourceBudget {
            max_steps: b.max_steps,
            max_input_bytes_read: b.max_input_bytes_read,
            max_scratch_bytes: b.max_scratch_bytes,
            max_builder_events: b.max_builder_events,
            max_rows: b.max_rows,
            max_constraint_count: b.max_constraint_count,
        },
        body: decode_body(k.body)?,
    })
}

fn output_type(t: &L2DataType) -> D {
    match t {
        L2DataType::Boolean => D::Boolean,
        L2DataType::Int32 => D::I32,
        L2DataType::Int64 => D::I64,
        L2DataType::Float32 => D::F32,
        L2DataType::Float64 => D::F64,
        L2DataType::Utf8 => D::Utf8,
    }
}

fn encode_cap(c: &Capability) -> w::Capability {
    let kind = match c {
        Capability::InputSlice(v) => Cap::Input(w::Input {
            id: v.id.clone(),
            offset: v.offset,
            length: v.length,
        }),
        Capability::Scratch(v) => Cap::Scratch(w::Scratch {
            id: v.id.clone(),
            max_bytes: v.max_bytes,
        }),
        Capability::OutputBuilder(v) => Cap::Builder(w::Builder {
            id: v.id.clone(),
            kind: output_type(&v.arrow_type) as i32,
            nullable: v.nullable,
            max_events: v.max_events,
        }),
    };
    w::Capability { kind: Some(kind) }
}
fn decode_cap(c: w::Capability) -> Result<Capability, String> {
    Ok(match c.kind.ok_or("missing capability")? {
        Cap::Input(v) => Capability::InputSlice(InputSliceCapability {
            id: v.id,
            offset: v.offset,
            length: v.length,
        }),
        Cap::Scratch(v) => Capability::Scratch(ScratchCapability {
            id: v.id,
            max_bytes: v.max_bytes,
        }),
        Cap::Builder(v) => Capability::OutputBuilder(OutputBuilderCapability {
            arrow_type: match v.kind() {
                D::Boolean => L2DataType::Boolean,
                D::I32 => L2DataType::Int32,
                D::I64 => L2DataType::Int64,
                D::F32 => L2DataType::Float32,
                D::F64 => L2DataType::Float64,
                D::Utf8 => L2DataType::Utf8,
                _ => return Err("unsupported output type".into()),
            },
            id: v.id,
            nullable: v.nullable,
            max_events: v.max_events,
        }),
    })
}

fn binary(op: Op, a: &ScalarExpr, b: &ScalarExpr) -> Expr {
    Expr::Binary(Box::new(w::Binary {
        op: op as i32,
        left: Some(Box::new(encode_expr(a))),
        right: Some(Box::new(encode_expr(b))),
    }))
}

fn encode_expr(e: &ScalarExpr) -> w::Expr {
    use ScalarExpr as E;
    use ScalarValue as V;
    let kind = match e {
        E::Const(v) => match v {
            V::Bool(x) => Expr::Boolean(*x),
            V::Int32(x) => Expr::I32Value(*x),
            V::Int64(x) => Expr::I64Value(*x),
            V::Float32Bits(x) => Expr::F32Bits(*x),
            V::Float64Bits(x) => Expr::F64Bits(*x),
            V::UInt32(x) => Expr::U32Value(*x),
            V::UInt64(x) => Expr::U64Value(*x),
            V::Bytes(x) => Expr::Literal(x.clone()),
        },
        E::Var(name) => Expr::Var(name.clone()),
        E::Bitcast { target, value } => {
            let t = match target {
                ScalarType::Bool => D::Boolean,
                ScalarType::Int32 => D::I32,
                ScalarType::Int64 => D::I64,
                ScalarType::Float32 => D::F32,
                ScalarType::Float64 => D::F64,
                ScalarType::UInt32 => D::U32,
                ScalarType::UInt64 => D::U64,
                ScalarType::Bytes => D::Binary,
                ScalarType::RowIndex => D::RowIndex,
            };
            Expr::Bitcast(Box::new(w::Cast {
                target: t as i32,
                value: Some(Box::new(encode_expr(value))),
            }))
        }
        E::Add(a, b) => binary(Op::Add, a, b),
        E::Sub(a, b) => binary(Op::Sub, a, b),
        E::Mul(a, b) => binary(Op::Mul, a, b),
        E::Min(a, b) => binary(Op::Min, a, b),
        E::Max(a, b) => binary(Op::Max, a, b),
        E::Eq(a, b) => binary(Op::Eq, a, b),
        E::Lt(a, b) => binary(Op::Lt, a, b),
        E::Le(a, b) => binary(Op::Le, a, b),
    };
    w::Expr { kind: Some(kind) }
}
fn operand(value: Option<Box<w::Expr>>) -> Result<Box<ScalarExpr>, String> {
    decode_expr(value.map(|e| *e)).map(Box::new)
}
fn decode_expr(e: Option<w::Expr>) -> Result<ScalarExpr, String> {
    use ScalarExpr as E;
    use ScalarValue as V;
    Ok(match e.and_then(|x| x.kind).ok_or("missing operand")? {
        Expr::Boolean(x) => E::Const(V::Bool(x)),
        Expr::I32Value(x) => E::Const(V::Int32(x)),
        Expr::I64Value(x) => E::Const(V::Int64(x)),
        Expr::F32Bits(x) => E::Const(V::Float32Bits(x)),
        Expr::F64Bits(x) => E::Const(V::Float64Bits(x)),
        Expr::U32Value(x) => E::Const(V::UInt32(x)),
        Expr::U64Value(x) => E::Const(V::UInt64(x)),
        Expr::Literal(x) => E::Const(V::Bytes(x)),
        Expr::Var(name) => E::Var(name),
        Expr::Bitcast(c) => E::Bitcast {
            target: match c.target() {
                D::Boolean => ScalarType::Bool,
                D::I32 => ScalarType::Int32,
                D::I64 => ScalarType::Int64,
                D::F32 => ScalarType::Float32,
                D::F64 => ScalarType::Float64,
                D::U32 => ScalarType::UInt32,
                D::U64 => ScalarType::UInt64,
                D::Binary => ScalarType::Bytes,
                D::RowIndex => ScalarType::RowIndex,
                _ => return Err("invalid cast target".into()),
            },
            value: operand(c.value)?,
        },
        Expr::Binary(b) => {
            let op = b.op();
            let (a, b) = (operand(b.left)?, operand(b.right)?);
            match op {
                Op::Add => E::Add(a, b),
                Op::Sub => E::Sub(a, b),
                Op::Mul => E::Mul(a, b),
                Op::Min => E::Min(a, b),
                Op::Max => E::Max(a, b),
                Op::Eq => E::Eq(a, b),
                Op::Lt => E::Lt(a, b),
                Op::Le => E::Le(a, b),
                Op::Invalid => return Err("invalid binary operation".into()),
            }
        }
    })
}

fn encode_body(body: &[L2CoreStmt]) -> Vec<w::Statement> {
    use L2CoreStmt as S;
    body.iter()
        .map(|s| {
            let kind = match s {
                S::ForRange {
                    index,
                    start,
                    end,
                    body,
                } => Stmt::ForRange(w::RangeLoop {
                    index: index.clone(),
                    start: Some(encode_expr(start)),
                    end: Some(encode_expr(end)),
                    body: encode_body(body),
                }),
                S::CursorLoop {
                    cursor,
                    limit,
                    progress,
                    body,
                } => Stmt::CursorLoop(w::CursorLoop {
                    cursor: cursor.clone(),
                    limit: Some(encode_expr(limit)),
                    progress: Some(encode_expr(progress)),
                    body: encode_body(body),
                }),
                S::ReadInput {
                    capability,
                    offset,
                    width,
                    bind,
                } => Stmt::ReadInput(w::Read {
                    capability: capability.clone(),
                    offset: Some(encode_expr(offset)),
                    width: Some(encode_expr(width)),
                    bind: bind.clone(),
                }),
                S::LetScalar { name, expr } => Stmt::LetScalar(w::Let {
                    name: name.clone(),
                    expr: Some(encode_expr(expr)),
                }),
                S::AppendValue { builder, value } => Stmt::AppendValue(w::Append {
                    builder: builder.clone(),
                    value: Some(encode_expr(value)),
                }),
                S::AppendNull { builder } => Stmt::AppendNull(builder.clone()),
                S::FailClosed { code } => Stmt::FailClosed(code.clone()),
                S::If {
                    cond,
                    then_body,
                    else_body,
                } => Stmt::Branch(w::Branch {
                    cond: Some(encode_expr(cond)),
                    then_body: encode_body(then_body),
                    else_body: encode_body(else_body),
                }),
            };
            w::Statement { kind: Some(kind) }
        })
        .collect()
}
fn decode_body(body: Vec<w::Statement>) -> Result<Vec<L2CoreStmt>, String> {
    use L2CoreStmt as S;
    body.into_iter()
        .map(|s| {
            Ok(match s.kind.ok_or("missing statement")? {
                Stmt::ForRange(r) => S::ForRange {
                    index: r.index,
                    start: decode_expr(r.start)?,
                    end: decode_expr(r.end)?,
                    body: decode_body(r.body)?,
                },
                Stmt::CursorLoop(r) => S::CursorLoop {
                    cursor: r.cursor,
                    limit: decode_expr(r.limit)?,
                    progress: decode_expr(r.progress)?,
                    body: decode_body(r.body)?,
                },
                Stmt::ReadInput(r) => S::ReadInput {
                    capability: r.capability,
                    offset: decode_expr(r.offset)?,
                    width: decode_expr(r.width)?,
                    bind: r.bind,
                },
                Stmt::LetScalar(r) => S::LetScalar {
                    name: r.name,
                    expr: decode_expr(r.expr)?,
                },
                Stmt::AppendValue(r) => S::AppendValue {
                    builder: r.builder,
                    value: decode_expr(r.value)?,
                },
                Stmt::AppendNull(builder) => S::AppendNull { builder },
                Stmt::FailClosed(code) => S::FailClosed { code },
                Stmt::Branch(r) => S::If {
                    cond: decode_expr(r.cond)?,
                    then_body: decode_body(r.then_body)?,
                    else_body: decode_body(r.else_body)?,
                },
            })
        })
        .collect()
}
