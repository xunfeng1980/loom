//! Lower a verified INTEGER/BOOLEAN expression to SSA. These operands are
//! widened to i64, leaving room for an exact product and a NULL sentinel.
//! Only constant opcodes, generated temporaries and typed integers enter IR.
use super::*;
use substrait_prost::expression::{literal::LiteralType as L, RexType};

#[derive(Default)]
pub(super) struct Emitter {
    pub body: String,
    pub allow_bigint: bool,
    counter: usize,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SlotType {
    Integer,
    Boolean,
    // Host VALUES and scalar projections use the full signed 64-bit domain.
    BigInt,
    // Required BIGINTs from a fixed record use every bit pattern, including
    // the sentinel. Only direct projection and COUNT can consume them.
    RequiredBigInt,
    // A validated span with no native SQL representation.
    SkippedBytes,
}
#[derive(Clone)]
pub(super) struct Slot {
    pub value: String,
    pub ty: SlotType,
    pub required: bool,
}
impl Slot {
    pub fn int(value: String) -> Self {
        Self {
            value,
            ty: SlotType::Integer,
            required: true,
        }
    }
    fn boolean(value: String) -> Self {
        Self {
            value,
            ty: SlotType::Boolean,
            required: true,
        }
    }
}
impl Emitter {
    pub(super) fn narrow_type(&self, t: &Type) -> Result<SlotType> {
        match t.kind {
            Some(Kind::Bool(_)) => Ok(SlotType::Boolean),
            Some(Kind::I32(_)) => Ok(SlotType::Integer),
            Some(Kind::I64(t))
                if self.allow_bigint && t.nullability == Nullability::Required as i32 =>
            {
                Ok(SlotType::BigInt)
            }
            _ => Err(Unsupported.into()),
        }
    }
    pub(super) fn required_type(&self, t: &Type) -> bool {
        matches!(
            t.kind,
            Some(Kind::Bool(ref inner)) if inner.nullability == Nullability::Required as i32
        ) || matches!(
            t.kind,
            Some(Kind::I32(ref inner)) if inner.nullability == Nullability::Required as i32
        ) || matches!(
            t.kind,
            Some(Kind::I64(ref inner)) if inner.nullability == Nullability::Required as i32
        )
    }
    pub fn temp(&mut self, expr: String) -> String {
        self.counter += 1;
        let name = format!("%t{}", self.counter);
        self.body.push_str(&format!("  {name} = {expr}\n"));
        name
    }
    pub fn test(&mut self, cond: &str, a: &str, b: &str) -> String {
        self.temp(format!("icmp {cond} i64 {a}, {b}"))
    }
    pub fn both(&mut self, a: &str, b: &str) -> String {
        self.temp(format!("and i1 {a}, {b}"))
    }
    pub fn choose(&mut self, test: &str, a: &str, b: &str) -> String {
        self.temp(format!("select i1 {test}, i64 {a}, i64 {b}"))
    }
    // Expressions in skipped CASE arms, filtered rows and the right side
    // of short-circuited predicates cannot raise an arithmetic exception.
    pub fn math(&mut self, op: &str, a: &str, b: &str, active: &str) -> String {
        let v = self.temp(format!("{op} i64 {a}, {b}"));
        let narrow = self.temp(format!("trunc i64 {v} to i32"));
        let wide = self.temp(format!("sext i32 {narrow} to i64"));
        let bad = self.test("ne", &v, &wide);
        let fail = self.both(active, &bad);
        let n = self.counter;
        self.body.push_str(&format!(
            "  br i1 {fail}, label %overflow, label %ok{n}\nok{n}:\n"
        ));
        v
    }
    fn math_bigint(&mut self, op: &str, a: &str, b: &str, active: &str) -> String {
        let a = self.temp(format!("sext i64 {a} to i128"));
        let b = self.temp(format!("sext i64 {b} to i128"));
        let wide = self.temp(format!("{op} i128 {a}, {b}"));
        let value = self.temp(format!("trunc i128 {wide} to i64"));
        let roundtrip = self.temp(format!("sext i64 {value} to i128"));
        let bad = self.temp(format!("icmp ne i128 {wide}, {roundtrip}"));
        let fail = self.both(active, &bad);
        let n = self.counter;
        self.body.push_str(&format!(
            "  br i1 {fail}, label %overflow, label %ok{n}\nok{n}:\n"
        ));
        value
    }
    // Nullable nested expressions assume the sentinel is reserved for NULL.
    pub fn expr(&mut self, q: &Query, x: &Expression, row: &[Slot], live: &str) -> Result<Slot> {
        let slot = self.project(q, x, row, live)?;
        if slot.ty == SlotType::RequiredBigInt {
            return Err(Unsupported.into());
        }
        Ok(slot)
    }
    pub fn project(&mut self, q: &Query, x: &Expression, row: &[Slot], live: &str) -> Result<Slot> {
        match x.rex_type.as_ref().context("missing expression")? {
            RexType::Literal(l) => match &l.literal_type {
                Some(L::I32(v)) => Ok(Slot::int(v.to_string())),
                Some(L::I64(v)) if self.allow_bigint => Ok(Slot {
                    value: v.to_string(),
                    ty: SlotType::BigInt,
                    required: true,
                }),
                Some(L::Boolean(v)) => Ok(Slot::boolean(i32::from(*v).to_string())),
                Some(L::Null(t)) => {
                    let ty = self.narrow_type(t)?;
                    ensure!(ty != SlotType::BigInt, "required BIGINT cannot be NULL");
                    Ok(Slot {
                        value: NULL.into(),
                        ty,
                        required: false,
                    })
                }
                _ => Err(Unsupported.into()),
            },
            RexType::Selection(_) => {
                let field = row.get(index(x)?).context("invalid field")?;
                if field.ty == SlotType::SkippedBytes {
                    return Err(Unsupported.into());
                }
                Ok(field.clone())
            }
            RexType::Cast(c) => {
                let target = c.r#type.as_ref().context("missing type")?;
                self.narrow_type(target)?;
                let mut slot = self.expr(
                    q,
                    c.input.as_deref().context("missing cast input")?,
                    row,
                    live,
                )?;
                slot.required &= self.required_type(target);
                Ok(slot)
            }
            RexType::IfThen(c) => {
                let mut pending = live.to_owned();
                let mut arms = vec![];
                let mut required = true;
                for branch in &c.ifs {
                    let cond = self.expr(
                        q,
                        branch.r#if.as_ref().context("missing condition")?,
                        row,
                        &pending,
                    )?;
                    let yes = self.test("eq", &cond.value, "1");
                    let active = self.both(&yes, &pending);
                    let v = self.expr(
                        q,
                        branch.then.as_ref().context("missing branch")?,
                        row,
                        &active,
                    )?;
                    let no = self.test("ne", &cond.value, "1");
                    pending = self.both(&pending, &no);
                    required &= v.required;
                    arms.push((yes, v.value));
                }
                let mut v = self.expr(
                    q,
                    c.r#else.as_deref().context("missing ELSE")?,
                    row,
                    &pending,
                )?;
                required &= v.required;
                for (yes, then) in arms.into_iter().rev() {
                    v.value = self.choose(&yes, &then, &v.value)
                }
                v.required = required;
                Ok(v)
            }
            RexType::ScalarFunction(f) => {
                let op = q.op(f.function_reference)?;
                let ty =
                    self.narrow_type(f.output_type.as_ref().context("missing function type")?)?;
                let mut args = f.arguments.iter();
                let a = self.expr(
                    q,
                    argument(args.next().context("missing argument")?)?,
                    row,
                    live,
                )?;
                if matches!(op, "is_null" | "is_not_null" | "not") {
                    if a.ty == SlotType::BigInt {
                        ensure!(op != "not", "BIGINT is not BOOLEAN");
                        return Ok(Slot::boolean(
                            if op == "is_not_null" { "1" } else { "0" }.into(),
                        ));
                    }
                    let cond = if op == "is_not_null" { "ne" } else { "eq" };
                    let test = self.test(cond, &a.value, if op == "not" { "0" } else { NULL });
                    let mut v = self.choose(&test, "1", "0");
                    if op == "not" {
                        let ok = self.test("ne", &a.value, NULL);
                        v = self.choose(&ok, &v, NULL)
                    }
                    return Ok(Slot {
                        value: v,
                        ty: SlotType::Boolean,
                        required: op != "not" || a.required,
                    });
                }
                let skip = match op {
                    "and" => Some("0"),
                    "or" => Some("1"),
                    _ => None,
                };
                let rhs = if let Some(force) = skip {
                    let need = self.test("ne", &a.value, force);
                    self.both(live, &need)
                } else {
                    live.to_owned()
                };
                let b = self.expr(
                    q,
                    argument(args.next().context("missing argument")?)?,
                    row,
                    &rhs,
                )?;
                let av = if a.ty == SlotType::BigInt {
                    "true".into()
                } else {
                    self.test("ne", &a.value, NULL)
                };
                let bv = if b.ty == SlotType::BigInt {
                    "true".into()
                } else {
                    self.test("ne", &b.value, NULL)
                };
                let valid = self.both(&av, &bv);
                if let Some(force) = skip {
                    let l = self.test("eq", &a.value, force);
                    let r = self.test("eq", &b.value, force);
                    let either = self.temp(format!("or i1 {l}, {r}"));
                    let other = self.choose(&valid, if op == "and" { "1" } else { "0" }, NULL);
                    return Ok(Slot {
                        value: self.choose(&either, force, &other),
                        ty: SlotType::Boolean,
                        required: a.required && b.required,
                    });
                }
                let v = match op {
                    "add" | "subtract" | "multiply" => {
                        let active = self.both(live, &valid);
                        let inst = match op {
                            "add" => "add",
                            "subtract" => "sub",
                            _ => "mul",
                        };
                        if a.ty == SlotType::BigInt || b.ty == SlotType::BigInt {
                            self.math_bigint(inst, &a.value, &b.value, &active)
                        } else {
                            self.math(inst, &a.value, &b.value, &active)
                        }
                    }
                    "least" | "greatest" => {
                        let cmp = self.test(
                            if op == "least" { "slt" } else { "sgt" },
                            &a.value,
                            &b.value,
                        );
                        self.choose(&cmp, &a.value, &b.value)
                    }
                    _ => {
                        let cond = match op {
                            "gt" => "sgt",
                            "gte" => "sge",
                            "lt" => "slt",
                            "lte" => "sle",
                            "equal" => "eq",
                            "not_equal" => "ne",
                            _ => return Err(Unsupported.into()),
                        };
                        let cmp = self.test(cond, &a.value, &b.value);
                        self.choose(&cmp, "1", "0")
                    }
                };
                Ok(Slot {
                    value: self.choose(&valid, &v, NULL),
                    ty,
                    required: a.required
                        && b.required
                        && self.required_type(
                            f.output_type.as_ref().context("missing function type")?,
                        ),
                })
            }
            _ => Err(Unsupported.into()),
        }
    }
}
