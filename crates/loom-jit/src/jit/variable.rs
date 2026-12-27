//! Layout-driven variable records. Every cursor advance and load is guarded in
//! generated LLVM. A short buffer suspends at the start of its last row, before
//! committing that row's SQL state, step count or text charge.
use super::emit::TextEncoding;
use super::*;
use loom_decode::record::{
    record_field::Kind, record_input::Repeat, record_term::Kind as Term, Input, RecordExpr,
    RecordField, RecordOp, RecordTerm,
};
use std::{mem::offset_of, ptr};

const BAD_SIZE: i32 = 256;
const EXPR_LIMIT: i32 = 384;
const TEXT_LIMIT: i32 = 512;
const ROW_LIMIT: i32 = 768;
const STEP_LIMIT: i32 = 769;
const RECORD_LIMIT: i32 = 1024;
const TRAILING_LIMIT: i32 = 1152;
const MAX_SLOTS: usize = 128;
pub(super) const DYNAMIC_ROW_TEXT: usize = usize::MAX - 1;
pub(super) const DYNAMIC_PREFIX_TEXT: usize = usize::MAX - 2;

pub(super) struct Cursor {
    pub min_stride: usize,
    pub max_bytes: usize,
    pub header_steps: usize,
    pub row_steps: usize,
    pub streamable: bool,
    pub prefix: bool,
    retain_header: bool,
    names: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scalar {
    I32,
    I64,
    F32,
    F64,
    Text,
    Bytes,
    Bool,
}

#[derive(Clone)]
struct NativeValue {
    value: String,
    valid: String,
    scalar: Scalar,
}

impl NativeValue {
    fn missing(scalar: Scalar) -> Self {
        Self {
            value: "0".into(),
            valid: "false".into(),
            scalar,
        }
    }
}

#[derive(Clone)]
struct RecordContext {
    origin: String,
    length: String,
    limit: String,
    row_start: String,
    bounded: bool,
}

struct Compiler<'a> {
    e: &'a mut Emitter,
    prefix_len: usize,
    slots: Vec<Option<NativeValue>>,
    fields: Vec<Slot>,
    outputs: Vec<Option<usize>>,
    optional: Vec<bool>,
    output_count: usize,
    pos: String,
    text: String,
    bits_left: String,
    bit_byte: String,
    bit_little: String,
    labels: usize,
}

impl<'a> Compiler<'a> {
    fn new(input: &'a Input, e: &'a mut Emitter) -> Self {
        let n = input.layout().prefix.len() + input.layout().row.len();
        Self {
            e,
            prefix_len: input.layout().prefix.len(),
            slots: Vec::with_capacity(n),
            fields: Vec::new(),
            outputs: vec![None; n],
            optional: vec![false; n],
            output_count: 0,
            pos: "%cursor".into(),
            text: "%text".into(),
            bits_left: "0".into(),
            bit_byte: "0".into(),
            bit_little: "false".into(),
            labels: 0,
        }
    }

    fn label(&mut self, stem: &str) -> String {
        self.labels += 1;
        format!("{stem}{}", self.labels)
    }

    fn guard(&mut self, bad: &str, code: i32) {
        let invalid = self.label("record_invalid");
        let valid = self.label("record_valid");
        self.e.body.push_str(&format!(
            "  br i1 {bad}, label %{invalid}, label %{valid}\n{invalid}:\n  store i64 %i, ptr %out, align 8\n  ret i32 {code}\n{valid}:\n"
        ));
    }

    fn active_guard(&mut self, active: &str, valid: &str, code: i32) {
        let missing = self.e.temp(format!("xor i1 {valid}, true"));
        let bad = self.e.both(active, &missing);
        self.guard(&bad, code);
    }

    fn set_slot(&mut self, index: usize, value: Option<NativeValue>) -> Result<()> {
        ensure!(
            index == self.slots.len() && index < MAX_SLOTS,
            "invalid record slot"
        );
        self.slots.push(value);
        Ok(())
    }

    fn output(&mut self, index: usize, optional: bool) {
        self.outputs[index] = Some(self.output_count);
        self.optional[index] = optional;
        self.output_count += 1;
    }

    fn slot(&mut self, index: usize, value: &NativeValue) -> Result<Slot> {
        let required = !self.optional[index];
        let mut slot = match value.scalar {
            Scalar::Text | Scalar::Bytes => {
                let offset = self.e.temp(format!("lshr i64 {}, 32", value.value));
                let base = if index < self.prefix_len {
                    "%header_data"
                } else {
                    "%data"
                };
                let address = self
                    .e
                    .temp(format!("getelementptr i8, ptr {base}, i64 {offset}"));
                let len = self.e.temp(format!("and i64 {}, 4294967295", value.value));
                let encoding = if value.scalar == Scalar::Bytes {
                    TextEncoding::Bytes
                } else {
                    TextEncoding::Utf8
                };
                let ty = if value.scalar == Scalar::Bytes {
                    SlotType::Bytes
                } else {
                    SlotType::Text
                };
                let cost = if index < self.prefix_len {
                    DYNAMIC_PREFIX_TEXT
                } else {
                    DYNAMIC_ROW_TEXT
                };
                self.e.text(address, len, encoding, cost, ty)
            }
            _ => {
                let ty = match value.scalar {
                    Scalar::I32 => SlotType::Integer,
                    Scalar::I64 if required => SlotType::RequiredBigInt,
                    Scalar::I64 => SlotType::BigInt,
                    Scalar::Bool => SlotType::Boolean,
                    Scalar::F32 => SlotType::Float32,
                    Scalar::F64 => SlotType::Float64,
                    Scalar::Text | Scalar::Bytes => unreachable!(),
                };
                let mut word = value.value.clone();
                if matches!(value.scalar, Scalar::F32 | Scalar::F64) {
                    let mask = if value.scalar == Scalar::F32 {
                        "2147483647"
                    } else {
                        "9223372036854775807"
                    };
                    let magnitude = self.e.temp(format!("and i64 {word}, {mask}"));
                    let nonzero = self.e.test("ne", &magnitude, "0");
                    word = self.e.choose(&nonzero, &word, "0");
                }
                Slot {
                    value: word,
                    ty,
                    required,
                }
            }
        };
        slot.required = required;
        self.e.set_valid(&mut slot, value.valid.clone());
        Ok(slot)
    }

    fn emit_slot(&mut self, index: usize, value: &NativeValue) -> Result<()> {
        let output = self.outputs[index];
        if output == Some(self.fields.len()) {
            let slot = self.slot(index, value)?;
            self.fields.push(slot);
        }
        Ok(())
    }

    fn position(&mut self, context: &RecordContext) -> String {
        self.e
            .temp(format!("sub i64 {}, {}", self.pos, context.origin))
    }

    fn expression(
        &mut self,
        expression: &RecordExpr,
        current: Option<NativeValue>,
        context: &RecordContext,
        _active: &str,
    ) -> Result<NativeValue> {
        use RecordOp::*;
        let mut nodes: Vec<NativeValue> = Vec::with_capacity(expression.terms.len());
        let mut stack = Vec::new();
        let pop = |stack: &mut Vec<usize>| stack.pop().ok_or(Unsupported);
        for term in &expression.terms {
            let value = match term.kind.as_ref().ok_or(Unsupported)? {
                Term::Integer(n) => NativeValue {
                    value: n.to_string(),
                    valid: "true".into(),
                    scalar: Scalar::I64,
                },
                Term::Field(index) => self
                    .slots
                    .get(*index as usize)
                    .and_then(Clone::clone)
                    .ok_or(Unsupported)?,
                Term::Op(code) => {
                    let op = RecordOp::try_from(*code).map_err(|_| Unsupported)?;
                    match op {
                        Current => current.clone().ok_or(Unsupported)?,
                        Index => NativeValue {
                            value: "%index".into(),
                            valid: "true".into(),
                            scalar: Scalar::I64,
                        },
                        Length => NativeValue {
                            value: context.length.clone(),
                            valid: "true".into(),
                            scalar: Scalar::I64,
                        },
                        Position => NativeValue {
                            value: self.position(context),
                            valid: "true".into(),
                            scalar: Scalar::I64,
                        },
                        True | False => NativeValue {
                            value: i64::from(op == True).to_string(),
                            valid: "true".into(),
                            scalar: Scalar::Bool,
                        },
                        ToInt => {
                            let a = nodes[pop(&mut stack)?].clone();
                            NativeValue {
                                scalar: Scalar::I64,
                                ..a
                            }
                        }
                        Negate => {
                            let a = nodes[pop(&mut stack)?].clone();
                            let pair = self.e.temp(format!(
                                "call {{ i64, i1 }} @llvm.ssub.with.overflow.i64(i64 0, i64 {})",
                                a.value
                            ));
                            let value =
                                self.e.temp(format!("extractvalue {{ i64, i1 }} {pair}, 0"));
                            let overflow =
                                self.e.temp(format!("extractvalue {{ i64, i1 }} {pair}, 1"));
                            let ok = self.e.temp(format!("xor i1 {overflow}, true"));
                            let valid = self.e.both(&a.valid, &ok);
                            NativeValue {
                                value,
                                valid,
                                scalar: Scalar::I64,
                            }
                        }
                        BitNot | Not => {
                            let a = nodes[pop(&mut stack)?].clone();
                            if op == BitNot {
                                let value = self.e.temp(format!("xor i64 {}, -1", a.value));
                                NativeValue {
                                    value,
                                    valid: a.valid,
                                    scalar: Scalar::I64,
                                }
                            } else {
                                let zero = self.e.test("eq", &a.value, "0");
                                let value = self.e.temp(format!("zext i1 {zero} to i64"));
                                NativeValue {
                                    value,
                                    valid: a.valid,
                                    scalar: Scalar::Bool,
                                }
                            }
                        }
                        Choose => {
                            let no = nodes[pop(&mut stack)?].clone();
                            let yes = nodes[pop(&mut stack)?].clone();
                            let cond = nodes[pop(&mut stack)?].clone();
                            let test = self.e.test("ne", &cond.value, "0");
                            let value = self.e.choose(&test, &yes.value, &no.value);
                            let branch = self.e.temp(format!(
                                "select i1 {test}, i1 {}, i1 {}",
                                yes.valid, no.valid
                            ));
                            let valid = self.e.both(&cond.valid, &branch);
                            NativeValue {
                                value,
                                valid,
                                scalar: yes.scalar,
                            }
                        }
                        And | Or => {
                            let b = nodes[pop(&mut stack)?].clone();
                            let a = nodes[pop(&mut stack)?].clone();
                            let force = if op == And { "0" } else { "1" };
                            let short = self.e.test("eq", &a.value, force);
                            let value = self.e.choose(&short, force, &b.value);
                            // The right operand must be valid only when evaluated.
                            let b_ok = self.e.temp(format!("or i1 {short}, {}", b.valid));
                            let valid = self.e.both(&a.valid, &b_ok);
                            NativeValue {
                                value,
                                valid,
                                scalar: Scalar::Bool,
                            }
                        }
                        _ => {
                            let b = nodes[pop(&mut stack)?].clone();
                            let a = nodes[pop(&mut stack)?].clone();
                            self.binary(op, a, b)?
                        }
                    }
                }
            };
            nodes.push(value);
            stack.push(nodes.len() - 1);
        }
        ensure!(
            stack.len() == 1 && stack[0] + 1 == nodes.len(),
            "invalid record expression"
        );
        Ok(nodes.pop().ok_or(Unsupported)?)
    }

    fn binary(&mut self, op: RecordOp, a: NativeValue, b: NativeValue) -> Result<NativeValue> {
        use RecordOp::*;
        let both = self.e.both(&a.valid, &b.valid);
        let (value, valid, scalar) = match op {
            Add | Sub | Mul => {
                let name = match op {
                    Add => "sadd",
                    Sub => "ssub",
                    _ => "smul",
                };
                let pair = self.e.temp(format!(
                    "call {{ i64, i1 }} @llvm.{name}.with.overflow.i64(i64 {}, i64 {})",
                    a.value, b.value
                ));
                let value = self.e.temp(format!("extractvalue {{ i64, i1 }} {pair}, 0"));
                let overflow = self.e.temp(format!("extractvalue {{ i64, i1 }} {pair}, 1"));
                let ok = self.e.temp(format!("xor i1 {overflow}, true"));
                (value, self.e.both(&both, &ok), Scalar::I64)
            }
            Div | Mod => {
                // LLVM has no signed divide-with-overflow intrinsic. Keep
                // invalid operands away from sdiv/srem even in a branch
                // whose value will be discarded by a short-circuit select.
                let valid = if op == Div {
                    let nonzero = self.e.test("ne", &b.value, "0");
                    let min = self.e.test("eq", &a.value, "-9223372036854775808");
                    let neg_one = self.e.test("eq", &b.value, "-1");
                    let overflow = self.e.both(&min, &neg_one);
                    let safe = self.e.temp(format!("xor i1 {overflow}, true"));
                    self.e.both(&nonzero, &safe)
                } else {
                    self.e.test("sgt", &b.value, "0")
                };
                let denominator = self.e.choose(&valid, &b.value, "1");
                let value = if op == Div {
                    self.e.temp(format!("sdiv i64 {}, {denominator}", a.value))
                } else {
                    let rem = self.e.temp(format!("srem i64 {}, {denominator}", a.value));
                    let negative = self.e.test("slt", &rem, "0");
                    let adjusted = self.e.temp(format!("add i64 {rem}, {denominator}"));
                    self.e.choose(&negative, &adjusted, &rem)
                };
                (value, self.e.both(&both, &valid), Scalar::I64)
            }
            Shl | Shr => {
                let low = self.e.test("sge", &b.value, "0");
                let high = self.e.test("slt", &b.value, "64");
                let in_range = self.e.both(&low, &high);
                let shift = self.e.choose(&in_range, &b.value, "0");
                if op == Shr {
                    let value = self.e.temp(format!("ashr i64 {}, {shift}", a.value));
                    (value, self.e.both(&both, &in_range), Scalar::I64)
                } else {
                    let wide_a = self.e.temp(format!("sext i64 {} to i128", a.value));
                    let wide_shift = self.e.temp(format!("zext i64 {shift} to i128"));
                    let wide = self.e.temp(format!("shl i128 {wide_a}, {wide_shift}"));
                    let value = self.e.temp(format!("trunc i128 {wide} to i64"));
                    let roundtrip = self.e.temp(format!("sext i64 {value} to i128"));
                    let same = self.e.temp(format!("icmp eq i128 {wide}, {roundtrip}"));
                    let ok = self.e.both(&in_range, &same);
                    (value, self.e.both(&both, &ok), Scalar::I64)
                }
            }
            BitAnd | BitOr | BitXor => {
                let inst = match op {
                    BitAnd => "and",
                    BitOr => "or",
                    _ => "xor",
                };
                (
                    self.e.temp(format!("{inst} i64 {}, {}", a.value, b.value)),
                    both,
                    Scalar::I64,
                )
            }
            Eq | Ne | Lt | Le | Gt | Ge => {
                let cond = match op {
                    Eq => "eq",
                    Ne => "ne",
                    Lt => "slt",
                    Le => "sle",
                    Gt => "sgt",
                    _ => "sge",
                };
                let test = self.e.test(cond, &a.value, &b.value);
                (
                    self.e.temp(format!("zext i1 {test} to i64")),
                    both,
                    Scalar::Bool,
                )
            }
            _ => return Err(Unsupported.into()),
        };
        Ok(NativeValue {
            value,
            valid,
            scalar,
        })
    }

    fn advance(
        &mut self,
        len: &str,
        active: &str,
        index: usize,
        context: &RecordContext,
    ) -> Result<String> {
        let used = self
            .e
            .temp(format!("sub i64 {}, {}", self.pos, context.row_start));
        let left = self.e.temp(format!("sub i64 %cap, {used}"));
        let beyond = self.e.test("ugt", len, &left);
        let over = self.e.both(active, &beyond);
        self.guard(&over, RECORD_LIMIT + index as i32);
        let avail = self
            .e
            .temp(format!("sub i64 {}, {}", context.limit, self.pos));
        let past = self.e.test("ugt", len, &avail);
        let short = self.e.both(active, &past);
        if context.bounded {
            self.guard(&short, RECORD_LIMIT + index as i32);
        } else {
            let needed = self.e.temp(format!("add i64 {used}, {len}"));
            let short_label = self.label("record_short");
            let read_label = self.label("record_read");
            self.e.body.push_str(&format!(
                "  br i1 {short}, label %{short_label}, label %{read_label}\n{short_label}:\n  store i64 {needed}, ptr %p_need, align 8\n  store i64 {index}, ptr %p_field, align 8\n  br label %stop\n{read_label}:\n"
            ));
        }
        Ok(self.e.temp(format!("add i64 {}, {len}", self.pos)))
    }

    fn size(
        &mut self,
        f: &RecordField,
        active: &str,
        index: usize,
        context: &RecordContext,
    ) -> Result<String> {
        let raw = if let Some(size) = &f.size {
            let value = self.expression(size, None, context, active)?;
            self.active_guard(active, &value.valid, EXPR_LIMIT + index as i32);
            value.value
        } else if f.size_eos {
            self.e
                .temp(format!("sub i64 {}, {}", context.limit, self.pos))
        } else {
            f.contents.len().to_string()
        };
        let negative = self.e.test("slt", &raw, "0");
        let bad = self.e.both(active, &negative);
        self.guard(&bad, BAD_SIZE + index as i32);
        Ok(self.e.choose(active, &raw, "0"))
    }

    fn load_integer(
        &mut self,
        f: &RecordField,
        pos: &str,
        active: &str,
        index: usize,
    ) -> Result<NativeValue> {
        use Kind::*;
        let (width, signed, big_endian, scalar) = match f.kind() {
            U1 => (1, false, false, Scalar::I32),
            S1 => (1, true, false, Scalar::I32),
            U2le => (2, false, false, Scalar::I32),
            U2be => (2, false, true, Scalar::I32),
            S2le => (2, true, false, Scalar::I32),
            S2be => (2, true, true, Scalar::I32),
            U4le => (4, false, false, Scalar::I64),
            U4be => (4, false, true, Scalar::I64),
            S4le => (4, true, false, Scalar::I32),
            S4be => (4, true, true, Scalar::I32),
            U8le => (8, false, false, Scalar::I64),
            U8be => (8, false, true, Scalar::I64),
            S8le => (8, true, false, Scalar::I64),
            S8be => (8, true, true, Scalar::I64),
            _ => return Err(Unsupported.into()),
        };
        // A skipped wide field can exceed the entire input chunk. Use
        // initialized frame storage instead of speculatively reading data.
        let ptr = self
            .e
            .temp(format!("getelementptr i8, ptr %data, i64 {pos}"));
        let addr = self
            .e
            .temp(format!("select i1 {active}, ptr {ptr}, ptr %p_cap"));
        let ty = format!("i{}", width * 8);
        let mut value = self.e.temp(format!("load {ty}, ptr {addr}, align 1"));
        if width > 1 && big_endian != cfg!(target_endian = "big") {
            value = self
                .e
                .temp(format!("call {ty} @llvm.bswap.{ty}({ty} {value})"));
        }
        if width < 8 {
            value = self.e.temp(format!(
                "{} {ty} {value} to i64",
                if signed { "sext" } else { "zext" }
            ));
        } else if !signed {
            let high = self.e.test("slt", &value, "0");
            let bad = self.e.both(active, &high);
            self.guard(&bad, -(index as i32 + 2));
        }
        Ok(NativeValue {
            value,
            valid: active.into(),
            scalar,
        })
    }

    fn load_float(
        &mut self,
        f: &RecordField,
        pos: &str,
        active: &str,
        index: usize,
    ) -> Result<NativeValue> {
        let (width, big_endian, scalar) = match f.kind() {
            Kind::F4le => (4, false, Scalar::F32),
            Kind::F4be => (4, true, Scalar::F32),
            Kind::F8le => (8, false, Scalar::F64),
            Kind::F8be => (8, true, Scalar::F64),
            _ => return Err(Unsupported.into()),
        };
        // A skipped wide field can exceed the entire input chunk. Use
        // initialized frame storage instead of speculatively reading data.
        let ptr = self
            .e
            .temp(format!("getelementptr i8, ptr %data, i64 {pos}"));
        let addr = self
            .e
            .temp(format!("select i1 {active}, ptr {ptr}, ptr %p_cap"));
        let ty = format!("i{}", width * 8);
        let mut value = self.e.temp(format!("load {ty}, ptr {addr}, align 1"));
        if big_endian != cfg!(target_endian = "big") {
            value = self
                .e
                .temp(format!("call {ty} @llvm.bswap.{ty}({ty} {value})"));
        }
        if width == 4 {
            value = self.e.temp(format!("zext i32 {value} to i64"));
        }
        let (mask, exponent) = if width == 4 {
            ("2139095040", "2139095040")
        } else {
            ("9218868437227405312", "9218868437227405312")
        };
        let bits = self.e.temp(format!("and i64 {value}, {mask}"));
        let non_finite = self.e.test("eq", &bits, exponent);
        let bad = self.e.both(active, &non_finite);
        self.guard(&bad, index as i32 + 2);
        Ok(NativeValue {
            value,
            valid: active.into(),
            scalar,
        })
    }

    fn bits(
        &mut self,
        f: &RecordField,
        active: &str,
        index: usize,
    ) -> Result<(NativeValue, String)> {
        let little = f.kind() == Kind::BitsLe;
        let width = f.bits as i64;
        let mismatch = if self.bits_left == "0" {
            "false".into()
        } else {
            let residual = self.e.test("ne", &self.bits_left, "0");
            let order = self
                .e
                .temp(format!("xor i1 {}, {}", self.bit_little, little));
            self.e.both(&residual, &order)
        };
        let bad = self.e.both(active, &mismatch);
        self.guard(&bad, index as i32 + 2);
        let too_far = self.e.test("ugt", &self.bits_left, &width.to_string());
        let remaining = self.e.temp(format!("sub i64 {width}, {}", self.bits_left));
        let remaining = self.e.choose(&too_far, "0", &remaining);
        let rounded = self.e.temp(format!("add i64 {remaining}, 7"));
        let len = self.e.temp(format!("udiv i64 {rounded}, 8"));
        let len = self.e.choose(active, &len, "0");
        Ok((
            NativeValue::missing(if width == 1 {
                Scalar::Bool
            } else if width <= 31 {
                Scalar::I32
            } else {
                Scalar::I64
            }),
            len,
        ))
    }

    fn validate_field(
        &mut self,
        f: &RecordField,
        current: Option<NativeValue>,
        context: &RecordContext,
        active: &str,
        code: i32,
    ) -> Result<()> {
        if let Some(valid) = &f.valid {
            let check = self.expression(valid, current, context, active)?;
            self.active_guard(active, &check.valid, EXPR_LIMIT + code);
            let failed = self.e.test("eq", &check.value, "0");
            let bad = self.e.both(active, &failed);
            self.guard(&bad, code + 2);
        }
        Ok(())
    }

    // Size-delimited strings consume the whole span, but stop validating
    // and exposing text at the first terminator. Unsized strings must find
    // their delimiter within the containing input (or bounded substream).
    fn byte_span(
        &mut self,
        f: &RecordField,
        active: &str,
        index: usize,
        context: &RecordContext,
    ) -> Result<String> {
        if f.pad_right.is_some() {
            return Err(Unsupported.into());
        }
        let start = self.pos.clone();
        let delimited = f.terminator.is_some() && f.size.is_none() && !f.size_eos;
        let len = if delimited {
            let left = self.e.temp(format!("sub i64 {}, {start}", context.limit));
            self.e.choose(active, &left, "0")
        } else {
            let size = self.size(f, active, index, context)?;
            self.pos = self.advance(&size, active, index, context)?;
            size
        };
        let Some(term) = f.terminator else {
            return Ok(len);
        };
        let end = self.e.temp(format!(
            "call i64 @loom_record_find(ptr %data, i64 {start}, i64 {len}, i8 {term})"
        ));
        if delimited {
            let missing = self.e.test("eq", &end, &len);
            let bad = self.e.both(active, &missing);
            self.guard(&bad, BAD_SIZE + index as i32);
            let span = self.e.temp(format!("add i64 {end}, 1"));
            let consumed = self.e.choose(active, &span, "0");
            self.pos = self.advance(&consumed, active, index, context)?;
        }
        Ok(end)
    }

    fn block(
        &mut self,
        fields: &[RecordField],
        index: &mut usize,
        context: RecordContext,
        active: &str,
        optional: bool,
        prefix: bool,
    ) -> Result<()> {
        let mut at = 0;
        while at < fields.len() {
            let f = &fields[at];
            let i = *index;
            *index += 1;
            let code = i as i32;
            if f.align || f.kind() == Kind::Group {
                self.bits_left = "0".into();
            }
            let field_active = if let Some(when) = &f.when {
                let condition = self.expression(when, None, &context, active)?;
                self.active_guard(active, &condition.valid, EXPR_LIMIT + code);
                let yes = self.e.test("ne", &condition.value, "0");
                self.e.both(active, &yes)
            } else {
                active.to_owned()
            };
            let optional = optional || f.when.is_some();
            if f.kind() == Kind::Group {
                self.set_slot(i, None)?;
                let children = f.children as usize;
                ensure!(at + children < fields.len(), "invalid record group");
                if f.size.is_none() && !f.size_eos {
                    if field_active == "false" {
                        self.skip_block(&fields[at + 1..=at + children], index, optional, prefix)?;
                    } else {
                        self.block(
                            &fields[at + 1..=at + children],
                            index,
                            context.clone(),
                            &field_active,
                            optional,
                            prefix,
                        )?;
                    }
                } else if field_active == "false" {
                    self.skip_block(&fields[at + 1..=at + children], index, optional, prefix)?;
                } else {
                    let len = self.size(f, &field_active, i, &context)?;
                    let start = self.pos.clone();
                    let parent_end = self.advance(&len, &field_active, i, &context)?;
                    self.pos = start.clone();
                    let nested = RecordContext {
                        origin: start,
                        length: len,
                        limit: parent_end.clone(),
                        row_start: context.row_start.clone(),
                        bounded: true,
                    };
                    self.block(
                        &fields[at + 1..=at + children],
                        index,
                        nested,
                        &field_active,
                        optional,
                        prefix,
                    )?;
                    self.pos = parent_end;
                    self.bits_left = "0".into();
                }
                at += children + 1;
                continue;
            }
            match f.kind() {
                Kind::Value => {
                    let value = f.value.as_ref().ok_or(Unsupported)?;
                    let mut value = self.expression(value, None, &context, &field_active)?;
                    self.active_guard(&field_active, &value.valid, EXPR_LIMIT + code);
                    value.valid = field_active.clone();
                    self.validate_field(f, Some(value.clone()), &context, &field_active, code)?;
                    self.set_slot(i, Some(value.clone()))?;
                    if !f.hidden {
                        self.output(i, optional);
                    }
                    if !prefix {
                        self.emit_slot(i, &value)?;
                    }
                }
                Kind::BitsBe | Kind::BitsLe => {
                    let start = self.pos.clone();
                    let (mut value, len) = self.bits(f, &field_active, i)?;
                    self.pos = self.advance(&len, &field_active, i, &context)?;
                    let safe = self.e.choose(&field_active, &start, "0");
                    let width = self.e.choose(&field_active, &f.bits.to_string(), "0");
                    let state = self.e.temp(format!("call {{ i64, i64, i64 }} @loom_record_bits(ptr %data, i64 {safe}, i64 {}, i64 {}, i64 {width}, i1 {})", self.bit_byte, self.bits_left, f.kind() == Kind::BitsLe));
                    value.value = self
                        .e
                        .temp(format!("extractvalue {{ i64, i64, i64 }} {state}, 0"));
                    let next_byte = self
                        .e
                        .temp(format!("extractvalue {{ i64, i64, i64 }} {state}, 1"));
                    let next_left = self
                        .e
                        .temp(format!("extractvalue {{ i64, i64, i64 }} {state}, 2"));
                    self.bit_byte = self.e.choose(&field_active, &next_byte, &self.bit_byte);
                    self.bits_left = self.e.choose(&field_active, &next_left, &self.bits_left);
                    self.bit_little = self.e.temp(format!(
                        "select i1 {field_active}, i1 {}, i1 {}",
                        f.kind() == Kind::BitsLe,
                        self.bit_little
                    ));
                    if f.bits == 64 {
                        let high = self.e.test("slt", &value.value, "0");
                        let bad = self.e.both(&field_active, &high);
                        self.guard(&bad, -(code + 2));
                    }
                    value.valid = field_active.clone();
                    self.validate_field(f, Some(value.clone()), &context, &field_active, code)?;
                    self.set_slot(i, Some(value.clone()))?;
                    if !f.hidden {
                        self.output(i, optional);
                    }
                    if !prefix {
                        self.emit_slot(i, &value)?;
                    }
                }
                Kind::Bytes | Kind::Utf8 | Kind::Ascii => {
                    let start = self.pos.clone();
                    let len = self.byte_span(f, &field_active, i, &context)?;
                    if !f.contents.is_empty() {
                        let mut mismatch = "false".to_owned();
                        for (j, expected) in f.contents.iter().enumerate() {
                            let at = self.e.temp(format!("add i64 {start}, {j}"));
                            let safe = self.e.choose(&field_active, &at, "0");
                            let addr = self
                                .e
                                .temp(format!("getelementptr i8, ptr %data, i64 {safe}"));
                            let byte = self.e.temp(format!("load i8, ptr {addr}, align 1"));
                            let same = self.e.temp(format!("icmp eq i8 {byte}, {expected}"));
                            let different = self.e.temp(format!("xor i1 {same}, true"));
                            mismatch = self.e.temp(format!("or i1 {mismatch}, {different}"));
                        }
                        let bad = self.e.both(&field_active, &mismatch);
                        self.guard(&bad, code + 2);
                    }
                    if f.kind() != Kind::Bytes {
                        let function = if f.kind() == Kind::Ascii {
                            "loom_record_ascii"
                        } else {
                            "loom_record_utf8"
                        };
                        let safe = self.e.choose(&field_active, &start, "0");
                        let valid = self.e.temp(format!(
                            "call i1 @{function}(ptr %data, i64 {safe}, i64 {len})"
                        ));
                        let invalid = self.e.temp(format!("xor i1 {valid}, true"));
                        let bad = self.e.both(&field_active, &invalid);
                        self.guard(&bad, code + 2);
                    }
                    self.validate_field(f, None, &context, &field_active, code)?;
                    if !f.hidden && !prefix {
                        self.charge(&len, &field_active, i, f.kind() == Kind::Bytes)?;
                    }
                    let shifted = self.e.temp(format!("shl i64 {start}, 32"));
                    let packed = self.e.temp(format!("or i64 {shifted}, {len}"));
                    let scalar = if f.kind() == Kind::Bytes {
                        Scalar::Bytes
                    } else {
                        Scalar::Text
                    };
                    let value = NativeValue {
                        value: packed,
                        valid: field_active.clone(),
                        scalar,
                    };
                    self.bits_left = self.e.choose(&field_active, "0", &self.bits_left);
                    self.set_slot(i, Some(value.clone()))?;
                    if !f.hidden {
                        self.output(i, optional);
                    }
                    if !prefix {
                        self.emit_slot(i, &value)?;
                    }
                }
                Kind::F4le | Kind::F4be | Kind::F8le | Kind::F8be => {
                    let start = self.pos.clone();
                    let width = if matches!(f.kind(), Kind::F4le | Kind::F4be) {
                        "4"
                    } else {
                        "8"
                    };
                    let len = self.e.choose(&field_active, width, "0");
                    self.pos = self.advance(&len, &field_active, i, &context)?;
                    let mut value = self.load_float(f, &start, &field_active, i)?;
                    self.validate_field(f, None, &context, &field_active, code)?;
                    value.valid = field_active.clone();
                    self.bits_left = self.e.choose(&field_active, "0", &self.bits_left);
                    self.set_slot(i, Some(value.clone()))?;
                    if !f.hidden {
                        self.output(i, optional);
                    }
                    if !prefix {
                        self.emit_slot(i, &value)?;
                    }
                }
                _ => {
                    let start = self.pos.clone();
                    let width = match f.kind() {
                        Kind::U1 | Kind::S1 => 1,
                        Kind::U2le | Kind::U2be | Kind::S2le | Kind::S2be => 2,
                        Kind::U4le | Kind::U4be | Kind::S4le | Kind::S4be => 4,
                        Kind::U8le | Kind::U8be | Kind::S8le | Kind::S8be => 8,
                        _ => return Err(Unsupported.into()),
                    };
                    let len = self.e.choose(&field_active, &width.to_string(), "0");
                    self.pos = self.advance(&len, &field_active, i, &context)?;
                    let mut value = self.load_integer(f, &start, &field_active, i)?;
                    self.validate_field(f, Some(value.clone()), &context, &field_active, code)?;
                    value.valid = field_active.clone();
                    self.bits_left = self.e.choose(&field_active, "0", &self.bits_left);
                    self.set_slot(i, Some(value.clone()))?;
                    if !f.hidden {
                        self.output(i, optional);
                    }
                    if !prefix {
                        self.emit_slot(i, &value)?;
                    }
                }
            }
            at += 1;
        }
        Ok(())
    }

    fn skip_block(
        &mut self,
        fields: &[RecordField],
        index: &mut usize,
        _optional: bool,
        prefix: bool,
    ) -> Result<()> {
        let mut at = 0;
        while at < fields.len() {
            let f = &fields[at];
            let i = *index;
            *index += 1;
            if f.kind() == Kind::Group {
                self.set_slot(i, None)?;
                let children = f.children as usize;
                ensure!(at + children < fields.len(), "invalid record group");
                self.skip_block(&fields[at + 1..=at + children], index, true, prefix)?;
                at += children + 1;
                continue;
            }
            let scalar = if f.kind() == Kind::Value {
                computed_scalar(f.value.as_ref().ok_or(Unsupported)?, &self.slots)?
            } else {
                scalar(f)?
            };
            let value = NativeValue::missing(scalar);
            self.set_slot(i, Some(value.clone()))?;
            if !f.hidden {
                self.output(i, true);
            }
            if !prefix {
                self.emit_slot(i, &value)?;
            }
            at += 1;
        }
        Ok(())
    }

    fn charge(&mut self, len: &str, active: &str, index: usize, bytes: bool) -> Result<()> {
        let charge = if bytes {
            self.e.temp(format!("mul i64 {len}, 2"))
        } else {
            len.to_owned()
        };
        let over = self.e.test("ugt", &charge, &self.text);
        let bad = self.e.both(active, &over);
        self.guard(&bad, TEXT_LIMIT + index as i32);
        let next = self.e.temp(format!("sub i64 {}, {charge}", self.text));
        self.text = self.e.choose(active, &next, &self.text);
        Ok(())
    }
}

fn scalar(f: &RecordField) -> Result<Scalar> {
    use Kind::*;
    Ok(match f.kind() {
        U1 | S1 | U2le | U2be | S2le | S2be | S4le | S4be => Scalar::I32,
        U4le | U4be | U8le | U8be | S8le | S8be => Scalar::I64,
        F4le | F4be => Scalar::F32,
        F8le | F8be => Scalar::F64,
        Bytes => Scalar::Bytes,
        Utf8 | Ascii => Scalar::Text,
        BitsBe | BitsLe if f.bits == 1 => Scalar::Bool,
        BitsBe | BitsLe if f.bits <= 31 => Scalar::I32,
        BitsBe | BitsLe => Scalar::I64,
        Value => Scalar::I64,
        Invalid | Group => return Err(Unsupported.into()),
    })
}

fn computed_scalar(expression: &RecordExpr, slots: &[Option<NativeValue>]) -> Result<Scalar> {
    use RecordOp::*;
    let mut stack = Vec::new();
    for term in &expression.terms {
        let scalar = match term.kind.as_ref().ok_or(Unsupported)? {
            Term::Integer(_) => Scalar::I64,
            Term::Field(index) => slots
                .get(*index as usize)
                .and_then(Option::as_ref)
                .map(|value| value.scalar)
                .ok_or(Unsupported)?,
            Term::Op(code) => match RecordOp::try_from(*code).map_err(|_| Unsupported)? {
                True | False | Not | Eq | Ne | Lt | Le | Gt | Ge | And | Or => Scalar::Bool,
                Choose => {
                    let no = stack.pop().ok_or(Unsupported)?;
                    let yes = stack.pop().ok_or(Unsupported)?;
                    stack.pop().ok_or(Unsupported)?;
                    ensure!(yes == no, "incompatible record branches");
                    stack.push(yes);
                    continue;
                }
                Current | Index | Length | Position | Negate | BitNot | ToInt | Add | Sub | Mul
                | Div | Mod | Shl | Shr | BitAnd | BitOr | BitXor => Scalar::I64,
                Invalid => return Err(Unsupported.into()),
            },
        };
        if let Some(Term::Op(code)) = &term.kind {
            let op = RecordOp::try_from(*code).map_err(|_| Unsupported)?;
            let arity = match op {
                Not | Negate | BitNot | ToInt => 1,
                Eq | Ne | Lt | Le | Gt | Ge | And | Or | Add | Sub | Mul | Div | Mod | Shl
                | Shr | BitAnd | BitOr | BitXor => 2,
                _ => 0,
            };
            for _ in 0..arity {
                stack.pop().ok_or(Unsupported)?;
            }
        }
        stack.push(scalar);
    }
    ensure!(stack.len() == 1, "invalid computed record field");
    Ok(stack[0])
}

fn constant_size(expression: &Option<RecordExpr>) -> Option<usize> {
    let [RecordTerm {
        kind: Some(Term::Integer(n)),
    }] = expression.as_ref()?.terms.as_slice()
    else {
        return None;
    };
    usize::try_from(*n).ok()
}

fn min_block(fields: &[RecordField]) -> usize {
    let mut at = 0;
    let mut total = 0usize;
    while at < fields.len() {
        let f = &fields[at];
        let children = f.children as usize;
        let size = if f.kind() == Kind::Group && f.when.is_some() {
            0
        } else if f.kind() == Kind::Group {
            let nested = min_block(&fields[at + 1..=at + children]);
            constant_size(&f.size).map_or(nested, |n| n.max(nested))
        } else if f.when.is_some() {
            0
        } else {
            match f.kind() {
                Kind::U1 | Kind::S1 => 1,
                Kind::U2le | Kind::U2be | Kind::S2le | Kind::S2be => 2,
                Kind::U4le | Kind::U4be | Kind::S4le | Kind::S4be | Kind::F4le | Kind::F4be => 4,
                Kind::U8le | Kind::U8be | Kind::S8le | Kind::S8be | Kind::F8le | Kind::F8be => 8,
                Kind::Bytes | Kind::Utf8 | Kind::Ascii => {
                    constant_size(&f.size).unwrap_or(f.contents.len())
                }
                Kind::BitsBe | Kind::BitsLe | Kind::Value | Kind::Group | Kind::Invalid => 0,
            }
        };
        total = total.saturating_add(size);
        at += children + 1;
    }
    total
}

pub(super) fn scan(input: &Input, e: &mut Emitter) -> Result<(Layout, Vec<Slot>)> {
    let layout = input.layout();
    if layout.repeat() == Repeat::Until || layout.row.is_empty() {
        return Err(Unsupported.into());
    }
    let min_stride = min_block(&layout.row);
    if min_stride == 0 {
        return Err(Unsupported.into());
    }
    if matches!(layout.row.last(), Some(f) if matches!(f.kind(), Kind::BitsBe | Kind::BitsLe) && !f.align)
    {
        return Err(Unsupported.into());
    }
    let (header_steps, row_steps) = input.step_cost();
    let mut c = Compiler::new(input, e);
    let first = c.e.test("eq", "%index", "0");
    let first = c.e.both(&first, "%uninitialized");
    c.e.body.push_str(&format!(
        "  br i1 {first}, label %record_header, label %record_resume\nrecord_header:\n"
    ));
    let enough_header = c.e.test("ult", "%steplimit", &header_steps.to_string());
    c.guard(&enough_header, STEP_LIMIT);
    let context = RecordContext {
        origin: "0".into(),
        length: "%n".into(),
        limit: "%n".into(),
        row_start: "%cursor".into(),
        bounded: false,
    };
    let mut index = 0;
    c.block(
        &layout.prefix,
        &mut index,
        context.clone(),
        "true",
        false,
        true,
    )?;
    ensure!(index == layout.prefix.len(), "invalid record header slots");
    let repeat = match layout.repeat() {
        Repeat::Once => "1".to_owned(),
        Repeat::Eos => "-1".to_owned(),
        Repeat::Count => {
            let count = c.expression(
                layout.count.as_ref().ok_or(Unsupported)?,
                None,
                &context,
                "true",
            )?;
            c.active_guard("true", &count.valid, EXPR_LIMIT);
            let negative = c.e.test("slt", &count.value, "0");
            c.guard(&negative, BAD_SIZE);
            count.value
        }
        Repeat::Until | Repeat::Invalid => return Err(Unsupported.into()),
    };
    for (i, value) in c.slots.iter().enumerate() {
        let (value, valid) = value.as_ref().map_or(("0".into(), "false".into()), |v| {
            (v.value.clone(), v.valid.clone())
        });
        let slot =
            c.e.temp(format!("getelementptr i64, ptr %p_prefix, i64 {}", i * 2));
        c.e.body
            .push_str(&format!("  store i64 {value}, ptr {slot}, align 8\n"));
        let valid_slot = c.e.temp(format!("getelementptr i64, ptr {slot}, i64 1"));
        let valid_word = c.e.temp(format!("zext i1 {valid} to i64"));
        c.e.body.push_str(&format!(
            "  store i64 {valid_word}, ptr {valid_slot}, align 8\n"
        ));
    }
    c.e.body
        .push_str(&format!("  store i64 {repeat}, ptr %p_repeat, align 8\n"));
    if layout.repeat() == Repeat::Count {
        let zero = c.e.test("eq", &repeat, "0");
        let no_rows = c.label("record_no_rows");
        let has_rows = c.label("record_has_rows");
        c.e.body.push_str(&format!(
            "  br i1 {zero}, label %{no_rows}, label %{has_rows}\n{no_rows}:\n"
        ));
        let row_text = c.text.clone();
        for (i, f) in layout.prefix.iter().enumerate() {
            if !f.hidden && matches!(f.kind(), Kind::Bytes | Kind::Utf8 | Kind::Ascii) {
                let len = c.e.temp(format!(
                    "sub i64 {}, {}",
                    c.slots[i].as_ref().ok_or(Unsupported)?.value,
                    "0"
                ));
                let len = c.e.temp(format!("and i64 {len}, 4294967295"));
                c.charge(&len, "true", i, f.kind() == Kind::Bytes)?;
            }
        }
        c.e.body.push_str(&format!("  store i64 {}, ptr %p_used, align 8\n  store i64 {}, ptr %p_final_text, align 8\n  br label %stop\n{has_rows}:\n", c.pos, c.text));
        c.text = row_text;
    }
    // A streaming prefix has its own byte cap. Commit it before reading
    // row zero, even if that row has not yet arrived.
    let header_left = c.bits_left.clone();
    let header_byte = c.bit_byte.clone();
    let header_little = c.bit_little.clone();
    c.e.body.push_str(&format!(
        "  br i1 %header_only, label %save_header, label %record_header_finish\nsave_header:\n  store i64 {}, ptr %p_used, align 8\n  store i64 {header_left}, ptr %p_left, align 8\n  store i64 {header_byte}, ptr %p_byte, align 8\n  %header_order = zext i1 {header_little} to i64\n  store i64 %header_order, ptr %p_order, align 8\n  br label %stop\n",
        c.pos
    ));
    c.e.body.push_str("record_header_finish:\n  br label %record_merge\nrecord_resume:\n  br label %record_merge\nrecord_merge:\n");
    let header_pos = c.pos.clone();
    c.pos = c.e.temp(format!(
        "phi i64 [ {header_pos}, %record_header_finish ], [ %cursor, %record_resume ]"
    ));
    c.bits_left = c.e.temp(format!(
        "phi i64 [ {header_left}, %record_header_finish ], [ %bits_left, %record_resume ]"
    ));
    c.bit_byte = c.e.temp(format!(
        "phi i64 [ {header_byte}, %record_header_finish ], [ %bit_byte, %record_resume ]"
    ));
    c.bit_little = c.e.temp(format!(
        "phi i1 [ {header_little}, %record_header_finish ], [ %bit_little, %record_resume ]"
    ));
    let prefix_scalars = c
        .slots
        .iter()
        .map(|value| value.as_ref().map(|value| value.scalar))
        .collect::<Vec<_>>();
    c.slots.clear();
    if prefix_scalars.len() < layout.prefix.len() {
        return Err(Unsupported.into());
    }
    for (i, scalar) in prefix_scalars
        .into_iter()
        .take(layout.prefix.len())
        .enumerate()
    {
        let Some(scalar) = scalar else {
            c.slots.push(None);
            continue;
        };
        let slot =
            c.e.temp(format!("getelementptr i64, ptr %p_prefix, i64 {}", i * 2));
        let raw = c.e.temp(format!("load i64, ptr {slot}, align 8"));
        let valid_slot = c.e.temp(format!("getelementptr i64, ptr {slot}, i64 1"));
        let valid_word = c.e.temp(format!("load i64, ptr {valid_slot}, align 8"));
        let valid = c.e.test("ne", &valid_word, "0");
        let value = NativeValue {
            value: raw,
            valid,
            scalar,
        };
        c.slots.push(Some(value));
    }
    for (i, f) in layout.prefix.iter().enumerate() {
        if !f.hidden && matches!(f.kind(), Kind::Bytes | Kind::Utf8 | Kind::Ascii) {
            let packed = &c.slots[i].as_ref().ok_or(Unsupported)?.value;
            let len = c.e.temp(format!("and i64 {packed}, 4294967295"));
            let active = c.slots[i].as_ref().ok_or(Unsupported)?.valid.clone();
            c.charge(&len, &active, i, f.kind() == Kind::Bytes)?;
        }
        if c.outputs[i].is_some() {
            let value = c.slots[i].clone().ok_or(Unsupported)?;
            let slot = c.slot(i, &value)?;
            c.fields.push(slot);
        }
    }
    ensure!(
        c.fields.len() == c.output_count,
        "invalid record header outputs"
    );
    let repeat_count = c.e.temp("load i64, ptr %p_repeat, align 8".into());
    if layout.repeat() == Repeat::Count {
        let too_many = c.e.test("ugt", &repeat_count, "%rowlimit");
        let truncated = c.label("record_truncated_repeat");
        let bounded = c.label("record_bounded_repeat");
        let field = layout.prefix.len() + layout.row.len() - 1;
        c.e.body.push_str(&format!(
            "  br i1 {too_many}, label %{truncated}, label %{bounded}\n{truncated}:\n  store i64 1, ptr %p_need, align 8\n  store i64 {field}, ptr %p_field, align 8\n  br label %stop\n{bounded}:\n"
        ));
    }
    let row_over = c.e.test("uge", "%index", "%rowlimit");
    c.guard(&row_over, ROW_LIMIT);
    let next_index = c.e.temp("add i64 %index, 1".into());
    let row_cost = c.e.temp(format!("mul i64 {next_index}, {row_steps}"));
    let total_cost = c.e.temp(format!("add i64 {row_cost}, {header_steps}"));
    let step_over = c.e.test("ugt", &total_cost, "%steplimit");
    c.guard(&step_over, STEP_LIMIT);
    let row_context = RecordContext {
        origin: "%origin".into(),
        length: "%n".into(),
        limit: "%n".into(),
        row_start: c.pos.clone(),
        bounded: false,
    };
    c.block(&layout.row, &mut index, row_context, "true", false, false)?;
    ensure!(
        index == layout.prefix.len() + layout.row.len(),
        "invalid record row slots"
    );
    let final_row = match layout.repeat() {
        Repeat::Once => "true".to_owned(),
        Repeat::Count => c.e.test("eq", &next_index, &repeat_count),
        Repeat::Eos => "false".to_owned(),
        Repeat::Until | Repeat::Invalid => unreachable!(),
    };
    if layout.repeat() != Repeat::Eos {
        let trailing = c.e.test("ne", &c.pos, "%n");
        let bad = c.e.both(&final_row, &trailing);
        c.guard(
            &bad,
            TRAILING_LIMIT + (layout.prefix.len() + layout.row.len()).saturating_sub(1) as i32,
        );
    }
    let cursor_next = if layout.repeat() == Repeat::Eos {
        c.pos.clone()
    } else {
        c.e.choose(&final_row, "%n", &c.pos)
    };
    c.e.body.push_str(&format!(
        "  %cursor_next = add i64 {cursor_next}, 0\n  %text_next = add i64 {}, 0\n  %bits_left_next = add i64 {}, 0\n  %bit_byte_next = add i64 {}, 0\n  %bit_little_next = and i1 {}, true\n",
        c.text, c.bits_left, c.bit_byte, c.bit_little
    ));
    let names = layout
        .prefix
        .iter()
        .chain(&layout.row)
        .map(|f| f.name.clone())
        .collect();
    Ok((
        Layout::Variable(Cursor {
            min_stride,
            max_bytes: input.max_bytes(),
            header_steps,
            row_steps,
            // An unsized delimiter search needs its entire containing
            // span. Keep such layouts buffered to avoid quadratic rescans.
            streamable: input.supports_streaming()
                && !layout
                    .prefix
                    .iter()
                    .chain(&layout.row)
                    .any(|f| f.terminator.is_some() && f.size.is_none() && !f.size_eos),
            prefix: !layout.prefix.is_empty(),
            retain_header: layout
                .prefix
                .iter()
                .any(|f| !f.hidden && matches!(f.kind(), Kind::Bytes | Kind::Utf8 | Kind::Ascii)),
            names,
        }),
        c.fields,
    ))
}

// -1 denotes EOS. A short header must leave the session uninitialized.
const UNINITIALIZED: i64 = -2;

pub(super) struct Resume {
    prefix: [i64; MAX_SLOTS * 2],
    pub header: Vec<u8>,
    repeat: i64,
    position: u64,
    left: u64,
    byte: u64,
    order: u64,
}

impl Default for Resume {
    fn default() -> Self {
        Self {
            prefix: [0; MAX_SLOTS * 2],
            header: Vec::new(),
            repeat: UNINITIALIZED,
            position: 0,
            left: 0,
            byte: 0,
            order: 0,
        }
    }
}

impl Resume {
    pub fn initialized(&self) -> bool {
        self.repeat != UNINITIALIZED
    }
    pub fn repeat(&self) -> Option<usize> {
        usize::try_from(self.repeat).ok()
    }
}

#[repr(C, align(8))]
struct Frame {
    out: *mut i64,
    rowlimit: u64,
    steplimit: u64,
    cap: u64,
    text: u64,
    used: u64,
    final_text: u64,
    rows: u64,
    need: u64,
    field: u64,
    repeat: i64,
    arena: u64,
    arena_used: u64,
    prefix: *mut i64,
    header: *const u8,
    header_only: u64,
    offset: u64,
    position: u64,
    left: u64,
    byte: u64,
    order: u64,
}

pub(super) fn loop_ir(start: &str, phis: &str, body: &str, end: &str) -> String {
    format!(
        r#"{intrinsics}{overflow}{helpers}define i32 @loom_jit_loop(ptr %data, i64 %n, ptr %frame) {{
entry:
  %out = load ptr, ptr %frame, align 1
  %p_limit = getelementptr i8, ptr %frame, i64 {limit}
  %p_steps = getelementptr i8, ptr %frame, i64 {steps}
  %p_cap = getelementptr i8, ptr %frame, i64 {cap}
  %p_text = getelementptr i8, ptr %frame, i64 {text}
  %p_used = getelementptr i8, ptr %frame, i64 {used}
  %p_final_text = getelementptr i8, ptr %frame, i64 {final_text}
  %p_rows = getelementptr i8, ptr %frame, i64 {rows}
  %p_need = getelementptr i8, ptr %frame, i64 {need}
  %p_field = getelementptr i8, ptr %frame, i64 {field}
  %p_repeat = getelementptr i8, ptr %frame, i64 {repeat}
  %p_arena = getelementptr i8, ptr %frame, i64 {arena}
  %p_arena_used = getelementptr i8, ptr %frame, i64 {arena_used}
  %prefix_ptr = getelementptr i8, ptr %frame, i64 {prefix}
  %p_prefix = load ptr, ptr %prefix_ptr, align 1
  %p_header = getelementptr i8, ptr %frame, i64 {header}
  %header_data = load ptr, ptr %p_header, align 1
  %p_header_only = getelementptr i8, ptr %frame, i64 {header_only}
  %header_flag = load i64, ptr %p_header_only, align 8
  %header_only = icmp ne i64 %header_flag, 0
  %repeat_start = load i64, ptr %p_repeat, align 8
  %uninitialized = icmp eq i64 %repeat_start, {uninitialized}
  %p_offset = getelementptr i8, ptr %frame, i64 {offset}
  %offset = load i64, ptr %p_offset, align 8
  %p_position = getelementptr i8, ptr %frame, i64 {position}
  %position = load i64, ptr %p_position, align 8
  %origin = sub i64 0, %position
  %p_left = getelementptr i8, ptr %frame, i64 {left}
  %left_start = load i64, ptr %p_left, align 8
  %p_byte = getelementptr i8, ptr %frame, i64 {byte}
  %byte_start = load i64, ptr %p_byte, align 8
  %p_order = getelementptr i8, ptr %frame, i64 {order}
  %order_start = load i64, ptr %p_order, align 8
  %little_start = icmp ne i64 %order_start, 0
  %rowlimit = load i64, ptr %p_limit, align 8
  %steplimit = load i64, ptr %p_steps, align 8
  %cap = load i64, ptr %p_cap, align 8
  %text_start = load i64, ptr %p_text, align 8
  %arena = load i64, ptr %p_arena, align 8
  %arena_used_start = load i64, ptr %p_arena_used, align 8
{start}  br label %loop
loop:
  %i = phi i64 [ 0, %entry ], [ %next, %latch ]
  %cursor = phi i64 [ 0, %entry ], [ %cursor_next, %latch ]
  %text = phi i64 [ %text_start, %entry ], [ %text_next, %latch ]
  %arena_used = phi i64 [ %arena_used_start, %entry ], [ %arena_used_next, %latch ]
  %bits_left = phi i64 [ %left_start, %entry ], [ %bits_left_next, %latch ]
  %bit_byte = phi i64 [ %byte_start, %entry ], [ %bit_byte_next, %latch ]
  %bit_little = phi i1 [ %little_start, %entry ], [ %bit_little_next, %latch ]
{phis}  %index = add i64 %i, %offset
  %done = icmp eq i64 %cursor, %n
  br i1 %done, label %stop, label %decode
decode:
{body}  br label %latch
latch:
  %next = add i64 %i, 1
  br label %loop
stop:
  %repeat_stop = load i64, ptr %p_repeat, align 8
  %count_stop = icmp sge i64 %repeat_stop, 0
  %count_short = icmp ult i64 %index, %repeat_stop
  %count_incomplete = and i1 %count_stop, %count_short
  br i1 %count_incomplete, label %stop_count_incomplete, label %stop_finish
stop_count_incomplete:
  %existing_need = load i64, ptr %p_need, align 8
  %has_need = icmp ne i64 %existing_need, 0
  %resume_need = select i1 %has_need, i64 %existing_need, i64 1
  store i64 %resume_need, ptr %p_need, align 8
  br label %stop_finish
stop_finish:
  br i1 %header_only, label %stop_commit, label %save_bits
save_bits:
  store i64 %bits_left, ptr %p_left, align 8
  store i64 %bit_byte, ptr %p_byte, align 8
  %order_end = zext i1 %bit_little to i64
  store i64 %order_end, ptr %p_order, align 8
  br label %stop_commit
stop_commit:
  %old_used = load i64, ptr %p_used, align 8
  %has_used = icmp ne i64 %old_used, -1
  %final_used = select i1 %has_used, i64 %old_used, i64 %cursor
  store i64 %final_used, ptr %p_used, align 8
  %old_text = load i64, ptr %p_final_text, align 8
  %has_text = icmp ne i64 %old_text, -1
  %final_text = select i1 %has_text, i64 %old_text, i64 %text
  store i64 %final_text, ptr %p_text, align 8
  store i64 %arena_used, ptr %p_arena_used, align 8
  store i64 %i, ptr %p_rows, align 8
{end}  ret i32 0
overflow:
  ret i32 1
}}
"#,
        intrinsics = record::INTRINSICS,
        overflow = intrinsics(),
        helpers = helpers(),
        limit = offset_of!(Frame, rowlimit),
        steps = offset_of!(Frame, steplimit),
        cap = offset_of!(Frame, cap),
        text = offset_of!(Frame, text),
        used = offset_of!(Frame, used),
        final_text = offset_of!(Frame, final_text),
        rows = offset_of!(Frame, rows),
        need = offset_of!(Frame, need),
        field = offset_of!(Frame, field),
        repeat = offset_of!(Frame, repeat),
        arena = offset_of!(Frame, arena),
        arena_used = offset_of!(Frame, arena_used),
        prefix = offset_of!(Frame, prefix),
        header = offset_of!(Frame, header),
        header_only = offset_of!(Frame, header_only),
        uninitialized = UNINITIALIZED,
        offset = offset_of!(Frame, offset),
        position = offset_of!(Frame, position),
        left = offset_of!(Frame, left),
        byte = offset_of!(Frame, byte),
        order = offset_of!(Frame, order),
    )
}

fn intrinsics() -> &'static str {
    "declare { i64, i1 } @llvm.sadd.with.overflow.i64(i64, i64)\ndeclare { i64, i1 } @llvm.ssub.with.overflow.i64(i64, i64)\ndeclare { i64, i1 } @llvm.smul.with.overflow.i64(i64, i64)\n"
}

fn helpers() -> &'static str {
    r#"define internal { i64, i64, i64 } @loom_record_bits(ptr %data, i64 %pos, i64 %initial_byte, i64 %initial_left, i64 %width, i1 %little) {
entry:
  br label %loop
loop:
  %read = phi i64 [ 0, %entry ], [ %read_next, %continue ]
  %value = phi i64 [ 0, %entry ], [ %value_next, %continue ]
  %byte = phi i64 [ %initial_byte, %entry ], [ %byte_next, %continue ]
  %left = phi i64 [ %initial_left, %entry ], [ %left_next, %continue ]
  %offset = phi i64 [ %pos, %entry ], [ %offset_next, %continue ]
  %done = icmp uge i64 %read, %width
  br i1 %done, label %finish, label %need
need:
  %empty = icmp eq i64 %left, 0
  br i1 %empty, label %load, label %have
load:
  %address = getelementptr i8, ptr %data, i64 %offset
  %loaded_byte = load i8, ptr %address, align 1
  %loaded = zext i8 %loaded_byte to i64
  %offset_plus = add i64 %offset, 1
  br label %have
have:
  %current_byte = phi i64 [ %loaded, %load ], [ %byte, %need ]
  %current_left = phi i64 [ 8, %load ], [ %left, %need ]
  %current_offset = phi i64 [ %offset_plus, %load ], [ %offset, %need ]
  %remaining = sub i64 %width, %read
  %take_big = icmp ugt i64 %current_left, %remaining
  %take = select i1 %take_big, i64 %remaining, i64 %current_left
  %be_shift = sub i64 %current_left, %take
  %le_shift = sub i64 8, %current_left
  %shift = select i1 %little, i64 %le_shift, i64 %be_shift
  %shifted = lshr i64 %current_byte, %shift
  %one = shl i64 1, %take
  %mask = sub i64 %one, 1
  %part = and i64 %shifted, %mask
  %be_value_shift = shl i64 %value, %take
  %le_part = shl i64 %part, %read
  %be_value = or i64 %be_value_shift, %part
  %le_value = or i64 %value, %le_part
  %value_next = select i1 %little, i64 %le_value, i64 %be_value
  %left_next = sub i64 %current_left, %take
  %read_next = add i64 %read, %take
  %byte_next = add i64 %current_byte, 0
  %offset_next = add i64 %current_offset, 0
  br label %continue
continue:
  br label %loop
finish:
  %empty_state = insertvalue { i64, i64, i64 } undef, i64 %value, 0
  %byte_state = insertvalue { i64, i64, i64 } %empty_state, i64 %byte, 1
  %left_state = insertvalue { i64, i64, i64 } %byte_state, i64 %left, 2
  ret { i64, i64, i64 } %left_state
}

define internal i64 @loom_record_find(ptr %data, i64 %pos, i64 %len, i8 %term) {
entry:
  br label %loop
loop:
  %i = phi i64 [ 0, %entry ], [ %next, %read ]
  %done = icmp uge i64 %i, %len
  br i1 %done, label %finish, label %read
read:
  %at = add i64 %pos, %i
  %address = getelementptr i8, ptr %data, i64 %at
  %byte = load i8, ptr %address, align 1
  %found = icmp eq i8 %byte, %term
  %next = add i64 %i, 1
  br i1 %found, label %finish, label %loop
finish:
  ret i64 %i
}

define internal i1 @loom_record_ascii(ptr %data, i64 %pos, i64 %len) {
entry:
  br label %loop
loop:
  %i = phi i64 [ 0, %entry ], [ %next, %next_block ]
  %done = icmp uge i64 %i, %len
  br i1 %done, label %valid, label %read
read:
  %at = add i64 %pos, %i
  %address = getelementptr i8, ptr %data, i64 %at
  %byte = load i8, ptr %address, align 1
  %high = icmp ugt i8 %byte, 127
  br i1 %high, label %invalid, label %next_block
next_block:
  %next = add i64 %i, 1
  br label %loop
valid:
  ret i1 true
invalid:
  ret i1 false
}

define internal i1 @loom_record_utf8(ptr %data, i64 %pos, i64 %len) {
entry:
  br label %loop
loop:
  %i = phi i64 [ 0, %entry ], [ %next, %advance ]
  %done = icmp uge i64 %i, %len
  br i1 %done, label %valid, label %read
read:
  %at = add i64 %pos, %i
  %address = getelementptr i8, ptr %data, i64 %at
  %byte = load i8, ptr %address, align 1
  %ascii = icmp ult i8 %byte, 128
  br i1 %ascii, label %one, label %two_test
one:
  %next_one = add i64 %i, 1
  br label %advance
two_test:
  %two_low = icmp uge i8 %byte, 194
  %two_high = icmp ule i8 %byte, 223
  %two = and i1 %two_low, %two_high
  br i1 %two, label %two_bytes, label %three_test
two_bytes:
  %two_end = add i64 %i, 2
  %two_short = icmp ugt i64 %two_end, %len
  br i1 %two_short, label %invalid, label %two_read
two_read:
  %two_at = add i64 %at, 1
  %two_address = getelementptr i8, ptr %data, i64 %two_at
  %two_b1 = load i8, ptr %two_address, align 1
  %two_b1_low = icmp uge i8 %two_b1, 128
  %two_b1_high = icmp ule i8 %two_b1, 191
  %two_valid = and i1 %two_b1_low, %two_b1_high
  br i1 %two_valid, label %advance_two, label %invalid
advance_two:
  br label %advance_by_two
three_test:
  %three_low = icmp uge i8 %byte, 224
  %three_high = icmp ule i8 %byte, 239
  %three = and i1 %three_low, %three_high
  br i1 %three, label %three_bytes, label %four_test
three_bytes:
  %three_end = add i64 %i, 3
  %three_short = icmp ugt i64 %three_end, %len
  br i1 %three_short, label %invalid, label %three_read
three_read:
  %three_at1 = add i64 %at, 1
  %three_address1 = getelementptr i8, ptr %data, i64 %three_at1
  %three_b1 = load i8, ptr %three_address1, align 1
  %three_at2 = add i64 %at, 2
  %three_address2 = getelementptr i8, ptr %data, i64 %three_at2
  %three_b2 = load i8, ptr %three_address2, align 1
  %three_b1_low = icmp uge i8 %three_b1, 128
  %three_b1_high = icmp ule i8 %three_b1, 191
  %three_b1_cont = and i1 %three_b1_low, %three_b1_high
  %three_b2_low = icmp uge i8 %three_b2, 128
  %three_b2_high = icmp ule i8 %three_b2, 191
  %three_b2_cont = and i1 %three_b2_low, %three_b2_high
  %three_cont = and i1 %three_b1_cont, %three_b2_cont
  %is_e0 = icmp eq i8 %byte, 224
  %e0_ok = icmp uge i8 %three_b1, 160
  %e0_bad = and i1 %is_e0, %three_b1_low
  %e0_really_bad = and i1 %e0_bad, %three_b1_cont
  %e0_wrong = icmp ult i8 %three_b1, 160
  %e0_fail = and i1 %is_e0, %e0_wrong
  %is_ed = icmp eq i8 %byte, 237
  %ed_wrong = icmp ugt i8 %three_b1, 159
  %ed_fail = and i1 %is_ed, %ed_wrong
  %special_fail = or i1 %e0_fail, %ed_fail
  %three_fail = or i1 %special_fail, %three_cont
  br i1 %three_cont, label %three_special, label %invalid
three_special:
  br i1 %special_fail, label %invalid, label %advance_three
advance_three:
  br label %advance_by_three
four_test:
  %four_low = icmp uge i8 %byte, 240
  %four_high = icmp ule i8 %byte, 244
  %four = and i1 %four_low, %four_high
  br i1 %four, label %four_bytes, label %invalid
four_bytes:
  %four_end = add i64 %i, 4
  %four_short = icmp ugt i64 %four_end, %len
  br i1 %four_short, label %invalid, label %four_read
four_read:
  %four_at1 = add i64 %at, 1
  %four_address1 = getelementptr i8, ptr %data, i64 %four_at1
  %four_b1 = load i8, ptr %four_address1, align 1
  %four_at2 = add i64 %at, 2
  %four_address2 = getelementptr i8, ptr %data, i64 %four_at2
  %four_b2 = load i8, ptr %four_address2, align 1
  %four_at3 = add i64 %at, 3
  %four_address3 = getelementptr i8, ptr %data, i64 %four_at3
  %four_b3 = load i8, ptr %four_address3, align 1
  %four_b1_low = icmp uge i8 %four_b1, 128
  %four_b1_high = icmp ule i8 %four_b1, 191
  %four_b1_cont = and i1 %four_b1_low, %four_b1_high
  %four_b2_low = icmp uge i8 %four_b2, 128
  %four_b2_high = icmp ule i8 %four_b2, 191
  %four_b2_cont = and i1 %four_b2_low, %four_b2_high
  %four_b3_low = icmp uge i8 %four_b3, 128
  %four_b3_high = icmp ule i8 %four_b3, 191
  %four_b3_cont = and i1 %four_b3_low, %four_b3_high
  %four_cont12 = and i1 %four_b1_cont, %four_b2_cont
  %four_cont = and i1 %four_cont12, %four_b3_cont
  %is_f0 = icmp eq i8 %byte, 240
  %f0_wrong = icmp ult i8 %four_b1, 144
  %f0_fail = and i1 %is_f0, %f0_wrong
  %is_f4 = icmp eq i8 %byte, 244
  %f4_wrong = icmp ugt i8 %four_b1, 143
  %f4_fail = and i1 %is_f4, %f4_wrong
  %four_special_fail = or i1 %f0_fail, %f4_fail
  br i1 %four_cont, label %four_special, label %invalid
four_special:
  br i1 %four_special_fail, label %invalid, label %advance_four
advance_four:
  br label %advance_by_four
advance_by_two:
  %next_two = add i64 %i, 2
  br label %advance_two_done
advance_two_done:
  br label %advance
advance_by_three:
  %next_three = add i64 %i, 3
  br label %advance_three_done
advance_three_done:
  br label %advance
advance_by_four:
  %next_four = add i64 %i, 4
  br label %advance_four_done
advance_four_done:
  br label %advance
advance:
  %next = phi i64 [ %next_one, %one ], [ %next_two, %advance_two_done ], [ %next_three, %advance_three_done ], [ %next_four, %advance_four_done ]
  br label %loop
valid:
  ret i1 true
invalid:
  ret i1 false
}

"#
}

pub(super) struct Progress {
    pub used: usize,
    pub rows: usize,
    pub need: usize,
    pub field: usize,
    pub repeat: Option<usize>,
    pub hit: bool,
}

pub(super) struct Budget {
    // Maximum cumulative steps for this invocation or stream session.
    pub steps: usize,
    pub cap: usize,
    pub text: usize,
}

impl Cursor {
    pub fn truncated(&self, row: usize, index: usize) -> anyhow::Error {
        let name = self.names.get(index).map_or("record", String::as_str);
        anyhow::anyhow!("record {row} field {name}: truncated record")
    }
}

impl Kernel {
    pub(super) fn consume(
        &self,
        data: &[u8],
        out: &mut [i64],
        offset: usize,
        budget: &mut Budget,
        resume: &mut Resume,
    ) -> Result<Progress> {
        self.consume_with(data, out, offset, budget, None, resume)
    }

    pub(super) fn consume_buffered(
        &self,
        data: &[u8],
        out: &mut [i64],
        budget: &mut Budget,
        output_rows: usize,
        arena: usize,
    ) -> Result<Progress> {
        self.consume_with(
            data,
            out,
            0,
            budget,
            Some((output_rows, arena)),
            &mut Resume::default(),
        )
    }

    fn consume_with(
        &self,
        data: &[u8],
        out: &mut [i64],
        offset: usize,
        budget: &mut Budget,
        buffered: Option<(usize, usize)>,
        resume: &mut Resume,
    ) -> Result<Progress> {
        let Layout::Variable(layout) = &self.layout else {
            bail!("expected a cursor kernel")
        };
        ensure!(
            layout
                .header_steps
                .checked_add(layout.row_steps)
                .is_some_and(|steps| steps > 0),
            "invalid record step cost"
        );
        let header_only = buffered.is_none() && layout.prefix && !resume.initialized();
        let arena = buffered.map_or(0, |(_, arena)| arena);
        // The buffered capacity is capped by MAX_ROWS even for aggregates.
        // Streams only materialize one output and use a 32-bit input index.
        let rows = match buffered {
            Some((capacity, _)) => capacity,
            None if self.aggregate => u32::MAX as usize,
            None => bail!("streaming requires a global aggregate"),
        };
        let words = if self.aggregate {
            self.initial.len()
        } else {
            rows.checked_mul(self.row_stride)
                .context("output size overflow")?
                .max(1)
        };
        let arena_words = arena.checked_add(7).context("text output size overflow")? / 8;
        ensure!(
            out.len()
                >= words
                    .checked_add(arena_words)
                    .context("output size overflow")?
                && budget.cap <= layout.max_bytes,
            "invalid cursor buffers"
        );
        let mut frame = Frame {
            out: out.as_mut_ptr(),
            rowlimit: rows as u64,
            steplimit: budget.steps as u64,
            cap: budget.cap as u64,
            text: budget.text as u64,
            used: u64::MAX,
            final_text: u64::MAX,
            rows: 0,
            need: 0,
            field: 0,
            repeat: resume.repeat,
            arena: arena as u64,
            arena_used: 0,
            prefix: resume.prefix.as_mut_ptr(),
            header: if buffered.is_some() {
                data.as_ptr()
            } else {
                resume.header.as_ptr()
            },
            header_only: u64::from(header_only),
            offset: offset as u64,
            position: resume.position,
            left: resume.left,
            byte: resume.byte,
            order: resume.order,
        };
        // SAFETY: each load is dominated by a generated extent check. Output
        // rows fit the bound above. Prefix slots have two words per checked
        // field. Their text offsets address the original buffered input or a
        // copy of the complete validated prefix, never another chunk. All
        // frame pointers stay live and unchanged for the duration of the call.
        let (code, hit) = unsafe {
            engine::call(
                &self.ir,
                &Source::Bytes(data),
                data.len(),
                ptr::from_mut(&mut frame).cast(),
            )?
        };
        if code == 1 {
            bail!("JIT INTEGER overflow");
        }
        // Negative field errors start at -2. -1 is reserved for projections.
        if code == -1 {
            bail!("non-finite scalar arithmetic result");
        }
        if code == ROW_LIMIT {
            bail!("record row budget exceeded");
        }
        if code == STEP_LIMIT {
            bail!("record step budget exceeded");
        }
        if code == record::TEXT_INVALID {
            bail!("record text validation failed");
        }
        if code == record::TEXT_LIMIT {
            bail!("record text or materialization byte budget exceeded");
        }
        if code != 0 {
            let row = offset + usize::try_from(out[0])?;
            let (base, reason) = match code {
                ..0 => (2, "unsigned value exceeds i64"),
                2..BAD_SIZE => (2, "record validation failed"),
                BAD_SIZE..EXPR_LIMIT => (BAD_SIZE, "invalid field size"),
                EXPR_LIMIT..TEXT_LIMIT => (EXPR_LIMIT, "record expression failed"),
                TEXT_LIMIT..ROW_LIMIT => (TEXT_LIMIT, "record text budget exceeded"),
                RECORD_LIMIT..TRAILING_LIMIT => (RECORD_LIMIT, "record byte budget exceeded"),
                TRAILING_LIMIT.. => (TRAILING_LIMIT, "trailing bytes after last record"),
                _ => bail!("invalid JIT status"),
            };
            let index = (code.abs() - base) as usize;
            let name = layout.names.get(index).context("invalid JIT status")?;
            bail!("record {row} field {name}: {reason}");
        }
        ensure!(frame.used <= data.len() as u64, "invalid record boundary");
        if header_only && frame.repeat != UNINITIALIZED && frame.repeat != 0 && layout.retain_header
        {
            resume.header.try_reserve_exact(frame.used as usize)?;
            resume
                .header
                .extend_from_slice(&data[..frame.used as usize]);
        }
        resume.position = resume
            .position
            .checked_add(frame.used)
            .context("stream position overflow")?;
        resume.repeat = frame.repeat;
        resume.left = frame.left;
        resume.byte = frame.byte;
        resume.order = frame.order;
        budget.text = frame.final_text as usize;
        if frame.final_text == u64::MAX {
            budget.text = frame.text as usize;
        }
        Ok(Progress {
            used: frame.used as usize,
            rows: frame.rows as usize,
            need: frame.need as usize,
            field: frame.field as usize,
            repeat: usize::try_from(frame.repeat).ok(),
            hit,
        })
    }
}
