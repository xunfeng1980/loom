//! Bounded postfix record expressions. The verifier checks every operand,
//! including branches that might never be selected for a particular row.
use super::{record_term::Kind, RecordExpr, RecordOp};
use RecordOp::*;

pub const MAX_TERMS: usize = 128;
const MAX_STACK: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExprType {
    Int,
    Bool,
}

#[derive(Clone, Copy)]
enum Node<T> {
    Integer(i64),
    Field(u32),
    Builtin(RecordOp),
    Unary(RecordOp, T),
    Binary(RecordOp, T, T),
    Conditional(T, T, T),
}

// Share the wire format checks and arities between type inference and
// evaluation. Operands always come from strictly earlier terms.
fn fold<T: Copy>(
    expr: &RecordExpr,
    initial: T,
    mut visit: impl FnMut(usize, Node<T>) -> Result<T, String>,
) -> Result<T, String> {
    if !(1..=MAX_TERMS).contains(&expr.terms.len()) {
        return Err("invalid record expression length".into());
    }
    let mut stack = [initial; MAX_STACK];
    let mut depth = 0usize;
    for (i, term) in expr.terms.iter().enumerate() {
        let mut pop = || {
            depth = depth
                .checked_sub(1)
                .ok_or("record expression stack underflow")?;
            Ok::<_, String>(stack[depth])
        };
        let node = match term.kind.as_ref().ok_or("empty record expression term")? {
            Kind::Integer(n) => Node::Integer(*n),
            Kind::Field(index) => Node::Field(*index),
            Kind::Op(code) => {
                let op = RecordOp::try_from(*code).map_err(|_| "unknown record operation")?;
                match op {
                    Invalid => return Err("invalid record operation".into()),
                    Current | Index | Length | Position | True | False => Node::Builtin(op),
                    Negate | BitNot | Not | ToInt => Node::Unary(op, pop()?),
                    Choose => {
                        let no = pop()?;
                        let yes = pop()?;
                        Node::Conditional(pop()?, yes, no)
                    }
                    Add | Sub | Mul | Div | Mod | Shl | Shr | BitAnd | BitOr | BitXor | Eq | Ne
                    | Lt | Le | Gt | Ge | And | Or => {
                        let rhs = pop()?;
                        Node::Binary(op, pop()?, rhs)
                    }
                }
            }
        };
        if depth == MAX_STACK {
            return Err("record expression stack limit exceeded".into());
        }
        stack[depth] = visit(i, node)?;
        depth += 1;
    }
    if depth != 1 {
        return Err("expected one record expression result".into());
    }
    Ok(stack[0])
}

/// A missing field type means this slot is unavailable to expressions.
pub fn verify(
    expr: &RecordExpr,
    fields: &[Option<ExprType>],
    current: Option<ExprType>,
    allow_index: bool,
) -> Result<ExprType, String> {
    use ExprType::*;
    fold(expr, Int, |_, node| match node {
        Node::Integer(_) | Node::Builtin(Length | Position) => Ok(Int),
        Node::Field(i) => fields
            .get(i as usize)
            .copied()
            .flatten()
            .ok_or_else(|| format!("unavailable or non-scalar record field {i}")),
        Node::Builtin(Current) => current.ok_or_else(|| "unavailable current value (_)".into()),
        Node::Builtin(Index) if allow_index => Ok(Int),
        Node::Builtin(Index) => Err("unavailable repeat index (_index)".into()),
        Node::Builtin(True | False) | Node::Unary(Not, Bool) => Ok(Bool),
        Node::Unary(Negate | BitNot, Int) | Node::Unary(ToInt, Int | Bool) => Ok(Int),
        Node::Binary(
            Add | Sub | Mul | Div | Mod | Shl | Shr | BitAnd | BitOr | BitXor,
            Int,
            Int,
        ) => Ok(Int),
        Node::Binary(Lt | Le | Gt | Ge, Int, Int) | Node::Binary(And | Or, Bool, Bool) => Ok(Bool),
        Node::Binary(Eq | Ne, a, b) if a == b => Ok(Bool),
        Node::Conditional(Bool, a, b) if a == b => Ok(a),
        _ => Err("incompatible record expression operand types".into()),
    })
}

fn binary(op: RecordOp, a: i64, b: i64) -> Result<i64, String> {
    let result = match op {
        Add => a.checked_add(b),
        Sub => a.checked_sub(b),
        Mul => a.checked_mul(b),
        Div if b == 0 => return Err("record division by zero".into()),
        Div => a.checked_div(b),
        // Kaitai defines a nonnegative modulus even for a negative dividend.
        Mod if b <= 0 => return Err("record modulus must be positive".into()),
        Mod => Some(a.rem_euclid(b)),
        Shl | Shr if !(0..64).contains(&b) => return Err("invalid record shift count".into()),
        // checked_shl alone would silently discard high bits.
        Shl => i64::try_from(i128::from(a) << b).ok(),
        Shr => Some(a >> b),
        BitAnd => Some(a & b),
        BitOr => Some(a | b),
        BitXor => Some(a ^ b),
        Eq => Some((a == b).into()),
        Ne => Some((a != b).into()),
        Lt => Some((a < b).into()),
        Le => Some((a <= b).into()),
        Gt => Some((a > b).into()),
        Ge => Some((a >= b).into()),
        _ => return Err("invalid binary record operation".into()),
    };
    result.ok_or_else(|| "record arithmetic overflow".into())
}

struct Context<'a> {
    fields: &'a [Option<i64>],
    current: Option<i64>,
    index: usize,
    size: usize,
    pos: usize,
}

impl Context<'_> {
    fn value(&self, nodes: &[Node<usize>], i: usize) -> Result<i64, String> {
        let value = |i| self.value(nodes, i);
        let boolean = |i| match value(i)? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(String::from("invalid record boolean")),
        };
        let int = |n| i64::try_from(n).map_err(|_| "record index or size overflow".into());
        match nodes[i] {
            Node::Integer(n) => Ok(n),
            Node::Field(i) => self
                .fields
                .get(i as usize)
                .copied()
                .flatten()
                .ok_or_else(|| format!("missing value for record field {i}")),
            Node::Builtin(Current) => self
                .current
                .ok_or_else(|| "missing current record value".into()),
            Node::Builtin(Index) => int(self.index),
            Node::Builtin(Length) => int(self.size),
            Node::Builtin(Position) => int(self.pos),
            Node::Builtin(True) => Ok(1),
            Node::Builtin(False) => Ok(0),
            // Enum slots contain the wire integer and booleans already use 0/1.
            Node::Unary(ToInt, a) => value(a),
            Node::Unary(Negate, a) => value(a)?
                .checked_neg()
                .ok_or_else(|| "record arithmetic overflow".into()),
            Node::Unary(BitNot, a) => Ok(!value(a)?),
            Node::Unary(Not, a) => Ok((!boolean(a)?).into()),
            Node::Binary(And, a, b) => Ok((boolean(a)? && boolean(b)?).into()),
            Node::Binary(Or, a, b) => Ok((boolean(a)? || boolean(b)?).into()),
            Node::Binary(op, a, b) => binary(op, value(a)?, value(b)?),
            Node::Conditional(cond, yes, no) => value(if boolean(cond)? { yes } else { no }),
            _ => Err("invalid record operation".into()),
        }
    }
}

/// Evaluate a verified expression. Only the selected branches read fields or
/// perform arithmetic. Every child has one parent, so this takes at most
/// MAX_TERMS visits without heap allocation on the success path.
pub fn eval(
    expr: &RecordExpr,
    fields: &[Option<i64>],
    current: Option<i64>,
    index: usize,
    size: usize,
    pos: usize,
) -> Result<i64, String> {
    let mut nodes = [Node::Integer(0); MAX_TERMS];
    let root = fold(expr, 0, |i, node| {
        nodes[i] = node;
        Ok(i)
    })?;
    Context {
        fields,
        current,
        index,
        size,
        pos,
    }
    .value(&nodes, root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::RecordTerm;
    use ExprType::*;
    use Kind::{Field, Integer};

    fn expr(terms: &[Kind]) -> RecordExpr {
        RecordExpr {
            terms: terms
                .iter()
                .map(|&kind| RecordTerm { kind: Some(kind) })
                .collect(),
        }
    }

    fn op(code: RecordOp) -> Kind {
        Kind::Op(code.into())
    }

    #[test]
    fn rejects_malformed_postfix_even_without_the_compiler() {
        for invalid in [
            RecordExpr::default(),
            RecordExpr {
                terms: vec![RecordTerm::default()],
            },
            expr(&[Kind::Op(999)]),
            expr(&[op(Invalid)]),
            expr(&[Integer(1), op(Add)]),
            expr(&[op(Not)]),
            expr(&[op(True), Integer(1), op(Choose)]),
            expr(&[Integer(1), Integer(2)]),
        ] {
            assert!(verify(&invalid, &[], None, false).is_err());
            assert!(eval(&invalid, &[], None, 0, 0, 0).is_err());
        }
        let mut deep = vec![Integer(0); MAX_STACK];
        deep.extend([op(Add); MAX_STACK - 1]);
        assert_eq!(verify(&expr(&deep), &[], None, false), Ok(Int));
        deep.insert(0, Integer(0));
        deep.push(op(Add));
        assert!(verify(&expr(&deep), &[], None, false).is_err());

        let mut long = vec![op(Not); MAX_TERMS];
        long[0] = op(False);
        assert_eq!(verify(&expr(&long), &[], None, false), Ok(Bool));
        assert_eq!(eval(&expr(&long), &[], None, 0, 0, 0), Ok(1));
        long.push(op(Not));
        assert!(verify(&expr(&long), &[], None, false).is_err());
    }

    #[test]
    fn type_checks_all_branches_and_contexts() {
        let fields = [Some(Int), Some(Bool), None];
        for invalid in [
            expr(&[op(Index)]),
            expr(&[op(Current)]),
            expr(&[Field(2)]),
            expr(&[Field(u32::MAX)]),
            expr(&[Field(0), op(Not)]),
            expr(&[Field(1), op(Negate)]),
            expr(&[Field(0), Field(1), op(Eq)]),
            expr(&[Field(0), Field(0), op(Or)]),
            expr(&[op(True), Field(1), op(Lt)]),
            expr(&[op(True), Field(0), Field(1), op(Choose)]),
            expr(&[op(True), Field(0), Field(2), op(Choose)]),
            expr(&[op(False), Field(3), op(And)]),
        ] {
            assert!(
                verify(&invalid, &fields, None, false).is_err(),
                "{invalid:?}"
            );
        }
        let valid = expr(&[
            op(Current),
            Field(1),
            op(Eq),
            op(Index),
            Field(0),
            op(Choose),
        ]);
        assert_eq!(verify(&valid, &fields, Some(Bool), true), Ok(Int));
    }

    #[test]
    fn skipped_operands_do_not_read_missing_fields_or_divide() {
        let guarded = expr(&[
            Field(0),
            Field(1),
            Integer(1),
            Integer(0),
            op(Div),
            op(Choose),
        ]);
        assert_eq!(
            verify(&guarded, &[Some(Bool), Some(Int)], None, false),
            Ok(Int)
        );
        assert_eq!(eval(&guarded, &[Some(1), Some(7)], None, 0, 0, 0), Ok(7));
        assert!(eval(&guarded, &[Some(1), None], None, 0, 0, 0).is_err());
        assert!(eval(&guarded, &[Some(0), Some(7)], None, 0, 0, 0).is_err());
        for (op_code, expected) in [(And, 0), (Or, 1)] {
            let boolean = expr(&[Field(0), Field(1), op(op_code)]);
            assert_eq!(
                eval(&boolean, &[Some(expected), None], None, 0, 0, 0),
                Ok(expected)
            );
            assert!(eval(&boolean, &[Some(1 - expected), None], None, 0, 0, 0).is_err());
        }
    }

    #[test]
    fn checked_integer_domain() {
        for (a, code, b) in [
            (i64::MAX, Add, 1),
            (i64::MIN, Sub, 1),
            (i64::MIN, Mul, -1),
            (i64::MIN, Div, -1),
            (1, Div, 0),
            (1, Mod, 0),
            (1, Mod, -2),
            (1, Shl, 63),
            (0, Shl, 64),
            (1, Shr, -1),
        ] {
            assert!(binary(code, a, b).is_err());
        }
        assert!(eval(&expr(&[Integer(i64::MIN), op(Negate)]), &[], None, 0, 0, 0).is_err());
        assert_eq!(binary(Shl, -1, 63), Ok(i64::MIN));
        assert_eq!(binary(Mod, -5, 3), Ok(1));
    }
}
