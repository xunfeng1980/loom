//! Interpreter for the closed subset emitted by frontend.rs. No raw SQL or
//! arbitrary external Plan can be passed to these operators.
use crate::Query;
use anyhow::{bail, ensure, Context, Result};
use loom_substrait_scan::program::{self, Op};
use prost::Message;
use substrait_prost::{
    expression::{
        field_reference::ReferenceType::DirectReference, literal::LiteralType,
        reference_segment::ReferenceType::StructField, RexType,
    },
    extensions::simple_extension_declaration::MappingType,
    function_argument::ArgType,
    plan_rel,
    read_rel::ReadType,
    rel::RelType as R,
    Expression, FunctionArgument, Plan, PlanRel, Rel, RelRoot,
};

type Cell = Option<i64>;
type Sink<'a> = dyn FnMut(&[Cell]) -> Result<()> + 'a;
const MAX_CELLS: usize = 1 << 20;

fn argument(a: &FunctionArgument) -> Result<&Expression> {
    let Some(ArgType::Value(x)) = &a.arg_type else {
        bail!("not a value argument")
    };
    Ok(x)
}

impl Query<'_> {
    /// Finish the complete query before returning any rows. Intermediate
    /// filters, projections and aggregates process one row at a time.
    pub fn execute(&self) -> Result<Vec<Vec<Cell>>> {
        let mut output = Vec::new();
        let width = self.columns()?.len();
        let input = self.root()?.input.as_ref().context("missing query input")?;
        self.visit(input, &mut |row| {
            ensure!(row.len() == width, "result schema mismatch");
            ensure!(
                (output.len() + 1) * width <= MAX_CELLS,
                "result exceeds cell budget"
            );
            output.push(row.to_vec());
            Ok(())
        })?;
        Ok(output)
    }

    fn signature(&self, anchor: u32) -> Result<&str> {
        let Some(MappingType::ExtensionFunction(f)) = self
            .plan
            .extensions
            .get(anchor as usize)
            .and_then(|d| d.mapping_type.as_ref())
        else {
            bail!("unknown function")
        };
        ensure!(f.function_anchor == anchor, "unknown anchor");
        Ok(&f.name)
    }

    fn eval(&self, x: &Expression, row: &[Cell]) -> Result<Cell> {
        match x.rex_type.as_ref().context("missing expression")? {
            RexType::Literal(l) => match l.literal_type.as_ref() {
                Some(LiteralType::Null(_)) => Ok(None),
                Some(LiteralType::I32(v)) => Ok(Some(i64::from(*v))),
                _ => bail!("unsupported literal"),
            },
            RexType::Selection(s) => {
                let Some(DirectReference(r)) = &s.reference_type else {
                    bail!("expected field reference")
                };
                let Some(StructField(f)) = &r.reference_type else {
                    bail!("expected struct field")
                };
                row.get(f.field as usize).copied().context("missing field")
            }
            // The compiler only inserts nullability widening for CASE.
            RexType::Cast(c) => self.eval(c.input.as_deref().context("missing cast input")?, row),
            RexType::IfThen(i) => {
                for branch in &i.ifs {
                    if self.eval(branch.r#if.as_ref().context("missing condition")?, row)?
                        == Some(1)
                    {
                        return self.eval(branch.then.as_ref().context("missing branch")?, row);
                    }
                }
                self.eval(i.r#else.as_deref().context("missing ELSE")?, row)
            }
            RexType::ScalarFunction(f) => {
                let [a, b] = f.arguments.as_slice() else {
                    bail!("expected binary function")
                };
                let (Some(l), Some(r)) =
                    (self.eval(argument(a)?, row)?, self.eval(argument(b)?, row)?)
                else {
                    return Ok(None);
                };
                let (l, r) = (i32::try_from(l)?, i32::try_from(r)?);
                let result = match self.signature(f.function_reference)? {
                    "add:i32_i32" => l.checked_add(r),
                    "subtract:i32_i32" => l.checked_sub(r),
                    "multiply:i32_i32" => l.checked_mul(r),
                    "least:any" => Some(l.min(r)),
                    "greatest:any" => Some(l.max(r)),
                    "gt:any_any" => Some(i32::from(l > r)),
                    "gte:any_any" => Some(i32::from(l >= r)),
                    "lt:any_any" => Some(i32::from(l < r)),
                    "lte:any_any" => Some(i32::from(l <= r)),
                    "equal:any_any" => Some(i32::from(l == r)),
                    "not_equal:any_any" => Some(i32::from(l != r)),
                    _ => bail!("unsupported function"),
                };
                Ok(Some(i64::from(result.context("INTEGER overflow")?)))
            }
            _ => bail!("unsupported expression"),
        }
    }

    fn visit(&self, rel: &Rel, emit: &mut Sink<'_>) -> Result<()> {
        match rel.rel_type.as_ref().context("missing relation")? {
            R::Read(read) => match read.read_type.as_ref().context("missing source")? {
                ReadType::VirtualTable(data) => {
                    for values in &data.expressions {
                        let row = values
                            .fields
                            .iter()
                            .map(|e| self.eval(e, &[]))
                            .collect::<Result<Vec<_>>>()?;
                        emit(&row)?;
                    }
                    Ok(())
                }
                ReadType::ExtensionTable(_) => {
                    // Extract the actual leaf of the checked plan and invoke the
                    // shared verifier, including its exact consumption check.
                    let root = RelRoot {
                        input: Some(rel.clone()),
                        names: vec!["value".into()],
                    };
                    let leaf = Plan {
                        version: self.plan.version.clone(),
                        expected_type_urls: self.plan.expected_type_urls.clone(),
                        relations: vec![PlanRel {
                            rel_type: Some(plan_rel::RelType::Root(root)),
                            ..Default::default()
                        }],
                        ..Default::default()
                    };
                    let p = program::verify(&leaf.encode_to_vec()).map_err(anyhow::Error::msg)?;
                    decode(&p, self.input.context("missing input")?, emit)
                }
                _ => bail!("unsupported source"),
            },
            R::Filter(filter) => {
                let test = filter.condition.as_deref().context("missing condition")?;
                self.visit(
                    filter.input.as_deref().context("missing filter input")?,
                    &mut |row| {
                        if self.eval(test, row)? == Some(1) {
                            emit(row)?
                        }
                        Ok(())
                    },
                )
            }
            R::Project(p) => {
                // The producer emits exactly the new expressions, in order.
                let mut output = Vec::with_capacity(p.expressions.len());
                self.visit(
                    p.input.as_deref().context("missing project input")?,
                    &mut |row| {
                        output.clear();
                        for x in &p.expressions {
                            output.push(self.eval(x, row)?)
                        }
                        emit(&output)
                    },
                )
            }
            R::Aggregate(agg) => {
                let sum = agg
                    .measures
                    .first()
                    .and_then(|m| m.measure.as_ref())
                    .context("missing SUM")?;
                ensure!(
                    self.signature(sum.function_reference)? == "sum:i32",
                    "unsupported aggregate"
                );
                let expr = argument(sum.arguments.first().context("missing SUM input")?)?;
                let mut total: Cell = None;
                self.visit(
                    agg.input.as_deref().context("missing aggregate input")?,
                    &mut |row| {
                        if let Some(v) = self.eval(expr, row)? {
                            total = Some(
                                total
                                    .unwrap_or(0)
                                    .checked_add(v)
                                    .context("BIGINT overflow")?,
                            );
                        }
                        Ok(())
                    },
                )?;
                emit(&[total])
            }
            _ => bail!("unsupported relation"),
        }
    }
}

fn decode(p: &program::Program, mut input: &[u8], emit: &mut Sink<'_>) -> Result<()> {
    ensure!(
        input.len() as u64 == p.size && blake3::hash(input) == p.hash,
        "DecodeScan input digest mismatch"
    );
    let mut prev = 0;
    let mut stack = Vec::with_capacity(program::MAX_OPS);
    for i in 0..p.rows {
        stack.clear();
        for op in if i == 0 { &p.first } else { &p.next } {
            let value = match op {
                Op::Previous => prev,
                Op::ReadI32Le => {
                    i32::from_le_bytes(input.split_off(..4).context("truncated seed")?.try_into()?)
                }
                Op::ReadI8 => i32::from(*input.split_off_first().context("missing byte")? as i8),
                Op::Add | Op::Sub => {
                    let rhs = stack.pop().context("missing right operand")?;
                    let lhs: i32 = stack.pop().context("missing left operand")?;
                    if *op == Op::Add {
                        lhs.checked_add(rhs)
                    } else {
                        lhs.checked_sub(rhs)
                    }
                    .context("decoder INTEGER overflow")?
                }
                _ => bail!("unsupported decoder instruction"),
            };
            stack.push(value);
        }
        prev = stack.pop().context("missing decoded value")?;
        emit(&[Some(i64::from(prev))])?;
    }
    ensure!(input.is_empty(), "trailing input bytes");
    Ok(())
}
