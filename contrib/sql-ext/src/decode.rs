//! Prove an exact, forward-only cursor before replacing the recursion with DecodeScan.
use crate::{
    expr::{call, ident, integer, Column, K},
    frontend::{table_name, Table},
};
use anyhow::{bail, ensure, Context, Result};
use loom_substrait_scan::program::{self, Op};
use prost::Message;
use sqlparser::ast::*;
use substrait_prost::{plan_rel, Plan};

fn col(x: &Expr, key: &str) -> bool {
    matches!(x, Expr::Identifier(i) if ident(i).is_ok_and(|n| n == key))
}

fn num(x: &Expr, n: i32) -> bool {
    matches!(integer(x), Ok(Some(v)) if v == n)
}

fn args<'a>(x: &'a Expr, expected: &str) -> Result<Vec<&'a Expr>> {
    let Expr::Function(f) = x else {
        bail!("expected {expected}")
    };
    let (n, args) = call(f)?;
    ensure!(n == expected, "expected {expected}");
    Ok(args)
}

fn one<'a>(x: &'a Expr, expected: &str) -> Result<&'a Expr> {
    let [arg] = args(x, expected)?[..] else {
        bail!("expected one argument to {expected}")
    };
    Ok(arg)
}

fn slice(x: &Expr) -> Result<(&Expr, &Expr)> {
    let Expr::Substring {
        expr,
        substring_from: Some(start),
        substring_for: Some(len),
        ..
    } = x
    else {
        bail!("expected substr(content, start, width)")
    };
    ensure!(col(expr, "content"), "expected source_bytes.content");
    Ok((start, len))
}

fn step(x: &Expr, pos: &str, val: &str, ops: &mut Vec<Op>) -> Result<()> {
    ensure!(
        ops.len() < program::MAX_OPS,
        "decode operation budget exceeded"
    );
    if col(x, val) {
        ops.push(Op::Previous);
    } else if let Expr::Nested(inner) = x {
        step(inner, pos, val, ops)?;
    } else if let Expr::BinaryOp { left, op, right } = x {
        let op = match op {
            BinaryOperator::Plus => Op::Add,
            BinaryOperator::Minus => Op::Sub,
            _ => bail!("unsupported recurrence operator"),
        };
        step(left, pos, val, ops)?;
        step(right, pos, val, ops)?;
        ops.push(op);
    } else {
        // Put the byte in the high octet of an INTEGER, then sign-extend it.
        let [word, shift] = args(x, "bitwise_right_shift_arithmetic")?[..] else {
            bail!("expected a signed byte read")
        };
        let Expr::BinaryOp {
            left,
            op: BinaryOperator::StringConcat,
            right,
        } = one(word, "from_big_endian_32")?
        else {
            bail!("expected a padded four-byte word")
        };
        let (start, len) = slice(left)?;
        ensure!(
            col(start, pos)
                && num(len, 1)
                && num(shift, 24)
                && matches!(&**right, Expr::Value(v)
                    if matches!(&v.value, Value::HexStringLiteral(s) if s == "000000")),
            "unproven signed byte read"
        );
        ops.push(Op::ReadI8);
    }
    Ok(())
}

fn parts(s: &Select) -> Result<(&Expr, &Expr, &TableWithJoins)> {
    let [SelectItem::UnnamedExpr(a), SelectItem::UnnamedExpr(b)] = s.projection.as_slice() else {
        bail!("expected two decoder expressions")
    };
    let [from] = s.from.as_slice() else {
        bail!("expected one decoder source")
    };
    Ok((a, b, from))
}

#[derive(Clone, Copy)]
pub(crate) enum Input<'a> {
    // Internal checked-plan adapters retain pinned DecodeScan inputs.
    Bound(Option<&'a [u8]>),
    // Distributed L2S1 programs bind fresh bytes through HostCatalog.
    Deferred,
}

pub(crate) fn lower(
    plan: &mut Plan,
    seed: &Select,
    next: &Select,
    alias: &str,
    columns: &[String],
    input: Input<'_>,
) -> Result<Table> {
    let [pos, val] = columns else {
        bail!("expected a cursor and value column")
    };
    ensure!(
        pos != val && pos != "content" && val != "content",
        "ambiguous decoder column"
    );
    let (cursor, head, src) = parts(seed)?;
    ensure!(
        num(cursor, 5)
            && table_name(&src.relation)? == "source_bytes"
            && src.joins.is_empty()
            && seed.selection.is_none(),
        "invalid decoder seed"
    );
    let (start, len) = slice(one(one(head, "from_big_endian_32")?, "reverse")?)?;
    ensure!(
        num(start, 1) && num(len, 4),
        "expected four-byte little-endian seed"
    );
    let (advance, body, from) = parts(next)?;
    let [join] = from.joins.as_slice() else {
        bail!("expected one CROSS JOIN")
    };
    ensure!(
        table_name(&from.relation)? == alias
            && !join.global
            && matches!(
                join.join_operator,
                JoinOperator::CrossJoin(JoinConstraint::None)
            )
            && table_name(&join.relation)? == "source_bytes",
        "invalid recursive source"
    );
    ensure!(
        matches!(advance, Expr::BinaryOp {left, op: BinaryOperator::Plus, right}
            if col(left, pos) && num(right, 1)),
        "unproven cursor advance"
    );
    let Some(Expr::BinaryOp {
        left,
        op: BinaryOperator::LtEq,
        right,
    }) = &next.selection
    else {
        bail!("unproven stop condition")
    };
    ensure!(
        col(left, pos) && col(one(right, "length")?, "content"),
        "unproven stop condition"
    );
    let mut ops = vec![];
    step(body, pos, val, &mut ops)?;
    ensure!(
        ops.iter().filter(|op| **op == Op::ReadI8).count() == 1,
        "expected exactly one input byte per step"
    );

    // Only the decoded value is visible. The cursor belongs to the runtime.
    table(plan, input, val, &ops)
}

pub(crate) fn table(plan: &mut Plan, input: Input<'_>, val: &str, ops: &[Op]) -> Result<Table> {
    ensure!(
        plan.expected_type_urls.is_empty(),
        "only one decoder is allowed"
    );
    let bytes = match input {
        Input::Bound(data) => program::encode(
            data.context("the host must grant --input")?,
            &[Op::ReadI32Le],
            ops,
        ),
        Input::Deferred => program::encode_input(&[Op::ReadI32Le], ops),
    }
    .map_err(anyhow::Error::msg)?;
    let mut leaf = Plan::decode(bytes.as_slice())?;
    plan.expected_type_urls = leaf.expected_type_urls;
    let Some(plan_rel::RelType::Root(root)) = leaf.relations.pop().and_then(|r| r.rel_type) else {
        bail!("invalid DecodeScan root")
    };
    Ok(Table {
        rel: root.input.context("missing decoder")?,
        columns: vec![Column::new(val.to_owned(), K::I32.ty(false))],
    })
}
