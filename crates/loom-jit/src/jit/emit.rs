//! Lower verified scalar expressions to SSA. Every nullable value has an
//! independent i1 validity bit; integer payloads reserve no NULL sentinel.
use super::*;
use std::collections::HashMap;
use substrait_prost::expression::{literal::LiteralType as L, RexType};

#[derive(Default)]
pub(super) struct Emitter {
    pub body: String,
    pub globals: String,
    pub allow_bigint: bool,
    pub word_values: bool,
    pub float_arithmetic: bool,
    counter: usize,
    validity: HashMap<String, String>,
    text: HashMap<String, Text>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SlotType {
    Integer,
    Boolean,
    // Host VALUES and scalar projections use the full signed 64-bit domain.
    BigInt,
    // Required physical BIGINTs also use every bit pattern. Keep this distinct
    // for the legacy fixed SUM and native-vector interfaces.
    RequiredBigInt,
    Float32,
    Float64,
    Text,
    Bytes,
    // A validated span with no native SQL representation.
    SkippedBytes,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TextEncoding {
    Utf8,
    Ascii,
    Bytes,
}
impl TextEncoding {
    pub fn code(self) -> i32 {
        match self {
            Self::Utf8 => 0,
            Self::Ascii => 1,
            Self::Bytes => 2,
        }
    }
    pub fn cost(self, len: usize) -> Option<usize> {
        match self {
            Self::Bytes => len.checked_mul(2),
            _ => Some(len),
        }
    }
}
#[derive(Clone)]
pub(super) struct Text {
    pub address: String,
    pub len: String,
    pub encoding: TextEncoding,
    pub cost: usize,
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
            Some(Kind::I64(_)) if self.allow_bigint => Ok(SlotType::BigInt),
            Some(Kind::Fp32(_)) => Ok(SlotType::Float32),
            Some(Kind::Fp64(_)) => Ok(SlotType::Float64),
            Some(Kind::String(_)) => Ok(SlotType::Text),
            _ => Err(Unsupported.into()),
        }
    }
    pub(super) fn required_type(&self, t: &Type) -> bool {
        let nullability = match t.kind {
            Some(Kind::Bool(ref inner)) => inner.nullability,
            Some(Kind::I32(ref inner)) => inner.nullability,
            Some(Kind::I64(ref inner)) => inner.nullability,
            Some(Kind::Fp32(ref inner)) => inner.nullability,
            Some(Kind::Fp64(ref inner)) => inner.nullability,
            Some(Kind::String(ref inner)) => inner.nullability,
            _ => return false,
        };
        nullability == Nullability::Required as i32
    }
    pub fn unique(&mut self) -> usize {
        self.counter += 1;
        self.counter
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
    fn either(&mut self, a: &str, b: &str) -> String {
        self.temp(format!("or i1 {a}, {b}"))
    }
    fn not_bit(&mut self, value: &str) -> String {
        self.temp(format!("xor i1 {value}, true"))
    }
    pub fn choose(&mut self, test: &str, a: &str, b: &str) -> String {
        self.temp(format!("select i1 {test}, i64 {a}, i64 {b}"))
    }
    fn choose_bit(&mut self, test: &str, a: &str, b: &str) -> String {
        self.temp(format!("select i1 {test}, i1 {a}, i1 {b}"))
    }
    fn choose_ptr(&mut self, test: &str, a: &str, b: &str) -> String {
        self.temp(format!("select i1 {test}, ptr {a}, ptr {b}"))
    }
    fn boolean_bit(&mut self, value: &str) -> String {
        self.choose(value, "1", "0")
    }
    pub fn valid(&mut self, slot: &Slot) -> String {
        if slot.required {
            return "true".into();
        }
        if let Some(valid) = self.validity.get(&slot.value) {
            return valid.clone();
        }
        // Compatibility for external fixed-record producers created before the
        // validity map existed. Their nullable INTEGER domain excludes i64::MIN.
        if matches!(slot.ty, SlotType::BigInt | SlotType::RequiredBigInt) {
            return "true".into();
        }
        assert!(matches!(slot.ty, SlotType::Integer | SlotType::Boolean));
        self.test("ne", &slot.value, NULL)
    }
    pub fn set_valid(&mut self, slot: &mut Slot, valid: String) {
        if !slot.required {
            self.validity.insert(slot.value.clone(), valid);
        }
    }
    pub fn text(
        &mut self,
        address: String,
        len: String,
        encoding: TextEncoding,
        cost: usize,
        ty: SlotType,
    ) -> Slot {
        let value = self.temp("add i64 0, 0".into());
        self.text.insert(
            value.clone(),
            Text {
                address,
                len,
                encoding,
                cost,
            },
        );
        Slot {
            value,
            ty,
            required: true,
        }
    }
    pub fn text_of(&self, slot: &Slot) -> Result<Text> {
        self.text
            .get(&slot.value)
            .cloned()
            .ok_or_else(|| Unsupported.into())
    }
    fn literal_text(&mut self, value: &str) -> Slot {
        self.counter += 1;
        let name = format!("@loom_text_{}", self.counter);
        let bytes = value.as_bytes();
        let storage_len = bytes.len().max(1);
        let encoded = if bytes.is_empty() {
            "\\00".to_owned()
        } else {
            bytes.iter().map(|byte| format!("\\{byte:02X}")).collect()
        };
        self.globals.push_str(&format!(
            "{name} = private unnamed_addr constant [{storage_len} x i8] c\"{encoded}\"\n"
        ));
        self.text(
            name,
            bytes.len().to_string(),
            TextEncoding::Utf8,
            bytes.len(),
            SlotType::Text,
        )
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
    fn float_operands(
        &mut self,
        a: &Slot,
        b: &Slot,
    ) -> Result<(&'static str, u32, String, String)> {
        ensure!(a.ty == b.ty, "floating comparison type mismatch");
        let (native, bits) = match a.ty {
            SlotType::Float32 => ("float", 32),
            SlotType::Float64 => ("double", 64),
            _ => return Err(Unsupported.into()),
        };
        let av = if bits == 32 {
            self.temp(format!("trunc i64 {} to i32", a.value))
        } else {
            a.value.clone()
        };
        let bv = if bits == 32 {
            self.temp(format!("trunc i64 {} to i32", b.value))
        } else {
            b.value.clone()
        };
        let af = self.temp(format!("bitcast i{bits} {av} to {native}"));
        let bf = self.temp(format!("bitcast i{bits} {bv} to {native}"));
        Ok((native, bits, af, bf))
    }

    fn float_math(&mut self, op: &str, a: &Slot, b: &Slot, active: &str) -> Result<String> {
        let (native, bits, af, bf) = self.float_operands(a, b)?;
        let inst = match op {
            "add" => "fadd",
            "subtract" => "fsub",
            "multiply" => "fmul",
            _ => return Err(Unsupported.into()),
        };
        // No fast-math flags. Check each intermediate before a later clamp
        // could hide an infinity or NaN from the caller.
        let v = self.temp(format!("{inst} {native} {af}, {bf}"));
        Ok(self.checked_float(native, bits, &v, active))
    }

    fn checked_float(&mut self, native: &str, bits: u32, v: &str, active: &str) -> String {
        let raw = self.temp(format!("bitcast {native} {v} to i{bits}"));
        let (word, mask) = if bits == 32 {
            (self.temp(format!("zext i32 {raw} to i64")), 0x7f800000_i64)
        } else {
            (raw, 0x7ff0000000000000_i64)
        };
        let exp = self.temp(format!("and i64 {word}, {mask}"));
        let bad = self.test("eq", &exp, &mask.to_string());
        let fail = self.both(active, &bad);
        let n = self.unique();
        self.body.push_str(&format!("  br i1 {fail}, label %fp_bad{n}, label %fp_ok{n}\nfp_bad{n}:\n  ret i32 -1\nfp_ok{n}:\n"));
        word
    }

    fn cast_value(&mut self, slot: &Slot, to: SlotType, live: &str, valid: &str) -> Result<String> {
        use SlotType::*;
        let value = &slot.value;
        Ok(match (slot.ty, to) {
            (from, to) if from == to => value.clone(),
            // All INTEGER payloads are already sign-extended to a word. Convert
            // directly to the requested precision to avoid double rounding.
            (Integer | BigInt | RequiredBigInt, Float32) => {
                let f = self.temp(format!("sitofp i64 {value} to float"));
                let raw = self.temp(format!("bitcast float {f} to i32"));
                self.temp(format!("zext i32 {raw} to i64"))
            }
            (Integer | BigInt | RequiredBigInt, Float64) => {
                let f = self.temp(format!("sitofp i64 {value} to double"));
                self.temp(format!("bitcast double {f} to i64"))
            }
            (Float32, Float64) => {
                let single = self.temp(format!("trunc i64 {value} to i32"));
                let single = self.temp(format!("bitcast i32 {single} to float"));
                let double = self.temp(format!("fpext float {single} to double"));
                self.temp(format!("bitcast double {double} to i64"))
            }
            (Float64, Float32) if self.float_arithmetic => {
                let double = self.temp(format!("bitcast i64 {value} to double"));
                let single = self.temp(format!("fptrunc double {double} to float"));
                let active = self.both(live, valid);
                self.checked_float("float", 32, &single, &active)
            }
            _ => return Err(Unsupported.into()),
        })
    }

    fn float_compare(&mut self, cond: &str, a: &Slot, b: &Slot) -> Result<String> {
        let (native, _, af, bf) = self.float_operands(a, b)?;
        Ok(self.temp(format!("fcmp {cond} {native} {af}, {bf}")))
    }
    fn text_compare(&mut self, op: &str, a: &Slot, b: &Slot) -> Result<String> {
        ensure!(matches!(op, "equal" | "not_equal"));
        let a = self.text_of(a)?;
        let b = self.text_of(b)?;
        let same = self.temp(format!(
            "call i1 @loom_jit_text_equal(ptr {}, i64 {}, i64 {}, ptr {}, i64 {}, i64 {})",
            a.address,
            a.len,
            a.encoding.code(),
            b.address,
            b.len,
            b.encoding.code()
        ));
        if op == "equal" {
            Ok(same)
        } else {
            Ok(self.not_bit(&same))
        }
    }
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
                Some(L::Fp32(v)) => {
                    ensure!(v.is_finite(), "REAL literal must be finite");
                    let bits = if *v == 0.0 { 0 } else { v.to_bits() };
                    Ok(Slot {
                        value: i64::from(bits).to_string(),
                        ty: SlotType::Float32,
                        required: true,
                    })
                }
                Some(L::Fp64(v)) => {
                    ensure!(v.is_finite(), "DOUBLE literal must be finite");
                    let bits = if *v == 0.0 { 0 } else { v.to_bits() };
                    Ok(Slot {
                        value: (bits as i64).to_string(),
                        ty: SlotType::Float64,
                        required: true,
                    })
                }
                Some(L::String(v)) => Ok(self.literal_text(v)),
                Some(L::Boolean(v)) => Ok(Slot::boolean(i32::from(*v).to_string())),
                Some(L::Null(t)) => {
                    let ty = self.narrow_type(t)?;
                    ensure!(!self.required_type(t), "required value cannot be NULL");
                    let mut slot = if matches!(ty, SlotType::Text | SlotType::Bytes) {
                        self.literal_text("")
                    } else {
                        Slot {
                            value: self.temp("add i64 0, 0".into()),
                            ty,
                            required: false,
                        }
                    };
                    slot.required = false;
                    self.set_valid(&mut slot, "false".into());
                    Ok(slot)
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
                let target_ty = self.narrow_type(target)?;
                let mut slot = self.project(
                    q,
                    c.input.as_deref().context("missing cast input")?,
                    row,
                    live,
                )?;
                let valid = self.valid(&slot);
                slot.value = self.cast_value(&slot, target_ty, live, &valid)?;
                slot.ty = target_ty;
                slot.required &= self.required_type(target);
                self.set_valid(&mut slot, valid);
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
                    ensure!(
                        cond.ty == SlotType::Boolean,
                        "CASE condition must be BOOLEAN"
                    );
                    let valid = self.valid(&cond);
                    let yes_value = self.test("eq", &cond.value, "1");
                    let yes = self.both(&valid, &yes_value);
                    let active = self.both(&yes, &pending);
                    let v = self.expr(
                        q,
                        branch.then.as_ref().context("missing branch")?,
                        row,
                        &active,
                    )?;
                    let no = self.not_bit(&yes);
                    pending = self.both(&pending, &no);
                    required &= v.required;
                    arms.push((yes, v));
                }
                let mut v = self.expr(
                    q,
                    c.r#else.as_deref().context("missing ELSE")?,
                    row,
                    &pending,
                )?;
                required &= v.required;
                let original = v.clone();
                for (yes, then) in arms.iter().rev() {
                    ensure!(then.ty == original.ty, "CASE result type mismatch");
                    let old = v.clone();
                    v.value = self.choose(yes, &then.value, &old.value);
                    if matches!(v.ty, SlotType::Text | SlotType::Bytes) {
                        let a = self.text_of(then)?;
                        let b = self.text_of(&old)?;
                        ensure!(a.encoding == b.encoding, "CASE text encoding mismatch");
                        let address = self.choose_ptr(yes, &a.address, &b.address);
                        let len = self.choose(yes, &a.len, &b.len);
                        self.text.insert(
                            v.value.clone(),
                            Text {
                                address,
                                len,
                                encoding: a.encoding,
                                cost: a.cost.max(b.cost),
                            },
                        );
                    }
                    let av = self.valid(then);
                    let bv = self.valid(&old);
                    let valid = self.choose_bit(yes, &av, &bv);
                    self.validity.insert(v.value.clone(), valid);
                }
                v.required = required;
                Ok(v)
            }
            RexType::ScalarFunction(f) => {
                let op = q.op(f.function_reference)?;
                if !matches!(
                    op,
                    "is_null"
                        | "is_not_null"
                        | "not"
                        | "and"
                        | "or"
                        | "add"
                        | "subtract"
                        | "multiply"
                        | "least"
                        | "greatest"
                        | "gt"
                        | "gte"
                        | "lt"
                        | "lte"
                        | "equal"
                        | "not_equal"
                ) {
                    return Err(Unsupported.into());
                }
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
                    let valid = self.valid(&a);
                    let test = if op == "not" {
                        ensure!(a.ty == SlotType::Boolean, "NOT requires BOOLEAN");
                        self.test("eq", &a.value, "0")
                    } else {
                        self.not_bit(&valid)
                    };
                    let mut result = Slot {
                        value: self.boolean_bit(&test),
                        ty: SlotType::Boolean,
                        required: true,
                    };
                    if op == "not" {
                        result.required = a.required;
                        self.set_valid(&mut result, valid);
                    } else if op == "is_not_null" {
                        result.value = self.boolean_bit(&valid);
                    }
                    return Ok(result);
                }
                let skip = match op {
                    "and" => Some("0"),
                    "or" => Some("1"),
                    _ => None,
                };
                let av = self.valid(&a);
                let rhs = if let Some(force) = skip {
                    ensure!(a.ty == SlotType::Boolean, "Boolean operator type mismatch");
                    let value = self.test("eq", &a.value, force);
                    let force = self.both(&av, &value);
                    let need = self.not_bit(&force);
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
                ensure!(args.next().is_none(), "too many function arguments");
                let bv = self.valid(&b);
                let both_valid = self.both(&av, &bv);
                if let Some(force) = skip {
                    ensure!(b.ty == SlotType::Boolean, "Boolean operator type mismatch");
                    let af = self.test("eq", &a.value, force);
                    let bf = self.test("eq", &b.value, force);
                    let af = self.both(&av, &af);
                    let bf = self.both(&bv, &bf);
                    let either = self.either(&af, &bf);
                    let ordinary = if op == "and" { "1" } else { "0" };
                    let value = self.choose(&either, force, ordinary);
                    let valid = self.either(&either, &both_valid);
                    let mut result = Slot {
                        value,
                        ty: SlotType::Boolean,
                        required: a.required && b.required,
                    };
                    self.set_valid(&mut result, valid);
                    return Ok(result);
                }
                let mut result = Slot {
                    value: String::new(),
                    ty,
                    required: a.required
                        && b.required
                        && self.required_type(
                            f.output_type.as_ref().context("missing function type")?,
                        ),
                };
                let value = match op {
                    "add" | "subtract" | "multiply"
                        if self.float_arithmetic
                            && matches!(a.ty, SlotType::Float32 | SlotType::Float64) =>
                    {
                        ensure!(a.ty == ty, "floating result type mismatch");
                        let active = self.both(live, &both_valid);
                        self.float_math(op, &a, &b, &active)?
                    }
                    "least" | "greatest"
                        if self.float_arithmetic
                            && matches!(a.ty, SlotType::Float32 | SlotType::Float64) =>
                    {
                        ensure!(a.ty == ty, "floating result type mismatch");
                        let cmp =
                            self.float_compare(if op == "least" { "ole" } else { "oge" }, &a, &b)?;
                        self.choose(&cmp, &a.value, &b.value)
                    }
                    "add" | "subtract" | "multiply" => {
                        ensure!(
                            matches!(a.ty, SlotType::Integer | SlotType::BigInt)
                                && matches!(b.ty, SlotType::Integer | SlotType::BigInt),
                            "arithmetic requires INTEGER"
                        );
                        let active = self.both(live, &both_valid);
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
                        ensure!(
                            matches!(a.ty, SlotType::Integer | SlotType::BigInt)
                                && matches!(b.ty, SlotType::Integer | SlotType::BigInt),
                            "least/greatest requires INTEGER"
                        );
                        let cmp = self.test(
                            if op == "least" { "slt" } else { "sgt" },
                            &a.value,
                            &b.value,
                        );
                        self.choose(&cmp, &a.value, &b.value)
                    }
                    "gt" | "gte" | "lt" | "lte" | "equal" | "not_equal" => {
                        let comparison = if matches!(a.ty, SlotType::Float32 | SlotType::Float64) {
                            let cond = match op {
                                "gt" => "ogt",
                                "gte" => "oge",
                                "lt" => "olt",
                                "lte" => "ole",
                                "equal" => "oeq",
                                _ => "one",
                            };
                            self.float_compare(cond, &a, &b)?
                        } else if matches!(a.ty, SlotType::Text | SlotType::Bytes) {
                            self.text_compare(op, &a, &b)?
                        } else {
                            ensure!(
                                (matches!(a.ty, SlotType::Integer | SlotType::BigInt)
                                    && matches!(b.ty, SlotType::Integer | SlotType::BigInt))
                                    || (a.ty == SlotType::Boolean && b.ty == SlotType::Boolean),
                                "comparison type mismatch"
                            );
                            let cond = match op {
                                "gt" => "sgt",
                                "gte" => "sge",
                                "lt" => "slt",
                                "lte" => "sle",
                                "equal" => "eq",
                                _ => "ne",
                            };
                            self.test(cond, &a.value, &b.value)
                        };
                        self.boolean_bit(&comparison)
                    }
                    _ => return Err(Unsupported.into()),
                };
                result.value = value;
                self.set_valid(&mut result, both_valid);
                Ok(result)
            }
            _ => Err(Unsupported.into()),
        }
    }
}
