//! Integer and boolean expressions in Kaitai precedence order. Resolve field
//! paths here so a device never has to parse text or look up identifiers.
use anyhow::{bail, ensure, Context, Result};
use loom_substrait_scan::record::{
    expression::MAX_TERMS, record_term::Kind, RecordExpr, RecordOp, RecordTerm,
};
use RecordOp::*;

const MAX_DEPTH: usize = 32;
const MAX_BYTES: usize = 4096;
const CHOICE: u8 = 1;
const COMPARISON: u8 = 4;
const UNARY: u8 = 11;

fn infix(token: &str) -> Option<(u8, RecordOp)> {
    Some(match token {
        "?" => (CHOICE, Choose),
        "or" => (2, Or),
        "and" => (3, And),
        "==" => (COMPARISON, Eq),
        "!=" => (COMPARISON, Ne),
        "<" => (COMPARISON, Lt),
        "<=" => (COMPARISON, Le),
        ">" => (COMPARISON, Gt),
        ">=" => (COMPARISON, Ge),
        "|" => (5, BitOr),
        "^" => (6, BitXor),
        "&" => (7, BitAnd),
        "<<" => (8, Shl),
        ">>" => (8, Shr),
        "+" => (9, Add),
        "-" => (9, Sub),
        "*" => (10, Mul),
        "/" => (10, Div),
        "%" => (10, Mod),
        _ => return None,
    })
}

fn name_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_'
}

fn starts_number(token: &str) -> bool {
    token.as_bytes().first().is_some_and(u8::is_ascii_digit)
}

// A qualified name or a path through an unrolled record is a single
// reference. The resolver must recognize the complete path, including any
// constant indexes.
fn path_length(text: &str) -> Result<usize> {
    let bytes = text.as_bytes();
    let mut i = 0;
    loop {
        ensure!(
            bytes.get(i).is_some_and(|&b| name_start(b)),
            "expected a name"
        );
        i += 1;
        while bytes
            .get(i)
            .is_some_and(|&b| name_start(b) || b.is_ascii_digit())
        {
            i += 1;
        }
        if bytes.get(i) == Some(&b'[') {
            i += 1;
            let start = i;
            while bytes.get(i).is_some_and(u8::is_ascii_digit) {
                i += 1;
            }
            ensure!(
                i > start
                    && (i == start + 1 || bytes[start] != b'0')
                    && bytes.get(i) == Some(&b']'),
                "expected a constant decimal array index"
            );
            i += 1;
        }
        if text[i..].starts_with("::") {
            i += 2;
        } else if bytes.get(i) == Some(&b'.') {
            i += 1;
        } else {
            return Ok(i);
        }
    }
}

fn integer(text: &str, negative: bool) -> Result<i64> {
    let (digits, radix) = match text.as_bytes() {
        [b'0', b'x' | b'X', ..] => (&text[2..], 16),
        [b'0', b'b' | b'B', ..] => (&text[2..], 2),
        [b'0', b'o' | b'O', ..] => (&text[2..], 8),
        [b'0', _, ..] => bail!("invalid leading zero in integer"),
        _ => (text, 10),
    };
    let n =
        i128::from_str_radix(&digits.replace('_', ""), radix).context("invalid Kaitai integer")?;
    i64::try_from(if negative { -n } else { n }).context("Kaitai integer exceeds i64")
}

struct Parser<'a> {
    rest: &'a str,
    token: &'a str,
    resolve: &'a dyn Fn(&str) -> Option<RecordTerm>,
    terms: Vec<RecordTerm>,
}

impl<'a> Parser<'a> {
    fn advance(&mut self) -> Result<&'a str> {
        let previous = self.token;
        let text = self.rest.trim_start();
        let n = match text.as_bytes() {
            [] => 0,
            [c, ..] if name_start(*c) => path_length(text)?,
            [c, ..] if c.is_ascii_digit() => text
                .bytes()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == b'_')
                .count(),
            [b'<' | b'>' | b'!' | b'=', b'=', ..] | [b'<', b'<', ..] | [b'>', b'>', ..] => 2,
            _ => 1,
        };
        (self.token, self.rest) = text.split_at(n);
        Ok(previous)
    }

    fn emit(&mut self, kind: Kind) -> Result<()> {
        ensure!(self.terms.len() < MAX_TERMS, "Kaitai expression too long");
        self.terms.push(RecordTerm { kind: Some(kind) });
        Ok(())
    }

    fn reference(&self, name: &str) -> Option<Kind> {
        let op = match name {
            "true" => True,
            "false" => False,
            _ => {
                if let Some(term) = (self.resolve)(name) {
                    return term.kind;
                }
                match name {
                    "_" => Current,
                    "_index" => Index,
                    "_io.size" => Length,
                    "_io.pos" => Position,
                    _ => return None,
                }
            }
        };
        Some(Kind::Op(op.into()))
    }

    fn convert_to_int(&mut self) -> Result<()> {
        if self.token == "(" {
            self.advance()?;
            ensure!(self.advance()? == ")", "expected .to_i without arguments");
        }
        self.emit(Kind::Op(ToInt.into()))
    }

    fn expression(&mut self, min: u8, depth: usize) -> Result<()> {
        ensure!(
            depth <= MAX_DEPTH,
            "Kaitai expression nesting exceeds {MAX_DEPTH}"
        );
        let token = self.advance()?;
        match token {
            "(" => {
                self.expression(CHOICE, depth + 1)?;
                ensure!(self.advance()? == ")", "expected ')' in Kaitai expression");
            }
            "not" => {
                // 'not x == y' negates the entire comparison.
                ensure!(min <= COMPARISON, "unexpected 'not' in Kaitai expression");
                self.expression(COMPARISON, depth + 1)?;
                self.emit(Kind::Op(Not.into()))?;
            }
            "-" if starts_number(self.token) => {
                let number = integer(self.advance()?, true)?;
                self.emit(Kind::Integer(number))?;
            }
            "+" | "-" | "~" => {
                self.expression(UNARY, depth + 1)?;
                match token {
                    "-" => self.emit(Kind::Op(Negate.into()))?,
                    "~" => self.emit(Kind::Op(BitNot.into()))?,
                    _ => {
                        // Preserve the integer check on a unary plus.
                        self.emit(Kind::Integer(0))?;
                        self.emit(Kind::Op(Add.into()))?;
                    }
                }
            }
            "" | "and" | "or" => bail!("expected an operand in Kaitai expression"),
            "_io.eof" => {
                self.emit(Kind::Op(Position.into()))?;
                self.emit(Kind::Op(Length.into()))?;
                self.emit(Kind::Op(Eq.into()))?;
            }
            _ if starts_number(token) => self.emit(Kind::Integer(integer(token, false)?))?,
            _ if name_start(token.as_bytes()[0]) => {
                // A nested field named to_i is a field access.
                if let Some(kind) = self.reference(token) {
                    self.emit(kind)?;
                } else if let Some(kind) =
                    token.strip_suffix(".to_i").and_then(|s| self.reference(s))
                {
                    self.emit(kind)?;
                    self.convert_to_int()?;
                } else {
                    bail!("unknown or unsupported Kaitai reference {token}");
                }
            }
            _ => bail!("unexpected Kaitai token {token:?}"),
        }

        if self.token == "." {
            self.advance()?;
            ensure!(self.advance()? == "to_i", "expected .to_i");
            self.convert_to_int()?;
        }

        let mut compared = false;
        while let Some((precedence, op)) = infix(self.token) {
            if precedence < min {
                break;
            }
            self.advance()?;
            if op == Choose {
                self.expression(CHOICE, depth + 1)?;
                ensure!(self.advance()? == ":", "expected ':' in Kaitai conditional");
                self.expression(CHOICE, depth + 1)?;
            } else {
                if precedence == COMPARISON {
                    ensure!(!compared, "chained Kaitai comparison");
                    compared = true;
                }
                self.expression(precedence + 1, depth + 1)?;
            }
            self.emit(Kind::Op(op.into()))?;
        }
        Ok(())
    }
}

/// Scan with the same token boundaries used by the parser. A nested field
/// named like a local instance must never trigger an unrelated evaluation.
pub(super) fn names(text: &str) -> Result<Vec<&str>> {
    ensure!(
        text.is_ascii() && text.len() <= MAX_BYTES,
        "invalid Kaitai expression text or length"
    );
    let mut parser = Parser {
        rest: text,
        token: "",
        terms: vec![],
        resolve: &|_| None,
    };
    let mut names = Vec::new();
    while !parser.rest.trim_start().is_empty() {
        parser.advance()?;
        let token = parser.token;
        if name_start(token.as_bytes()[0]) {
            names.push(token.strip_suffix(".to_i").unwrap_or(token));
        }
    }
    Ok(names)
}

pub(super) fn parse(
    text: &str,
    resolve: &dyn Fn(&str) -> Option<RecordTerm>,
) -> Result<RecordExpr> {
    ensure!(
        text.is_ascii() && text.len() <= MAX_BYTES,
        "invalid Kaitai expression text or length"
    );
    let mut parser = Parser {
        rest: text,
        token: "",
        terms: vec![],
        resolve,
    };
    parser.advance()?;
    parser.expression(CHOICE, 0)?;
    ensure!(
        parser.token.is_empty(),
        "unexpected Kaitai token {:?}",
        parser.token
    );
    Ok(RecordExpr {
        terms: parser.terms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_substrait_scan::record::expression::{eval, verify, ExprType::*};

    #[test]
    fn honors_kaitai_precedence_and_checked_i64_literals() {
        for (source, ty, expected) in [
            ("-9223372036854775808", Int, i64::MIN),
            ("0x7fff_ffff_FFFF_FFFF", Int, i64::MAX),
            ("+(0o10 + 0b0010) - -1", Int, 11),
            ("7 / 2 + -5 % 3", Int, 4),
            ("8 - 3 - 1", Int, 4),
            ("1 << 1 + 2 * 2", Int, 32),
            ("~0 & 0xFF >> 4 ^ 2 | 1", Int, 13),
            ("not 4 & 3 != 0 and false or true", Bool, 1),
            ("true or false and false", Bool, 1),
            ("not not true == false", Bool, 0),
            ("-true.to_i + (false or 4 < 5).to_i() * 2", Int, 1),
            ("false ? 1/0 : true ? 2 : 3", Int, 2),
            ("true ? false ? 3 : 4 : 5", Int, 4),
            ("1 <= 2 and 3 >= 3 and 4 > 3 and 2 < 5", Bool, 1),
            ("_index + _ + _io.size - _io.pos", Int, 12),
        ] {
            let expr = parse(source, &|_| None).unwrap();
            assert_eq!(verify(&expr, &[], Some(Int), true), Ok(ty), "{source}");
            assert_eq!(
                eval(&expr, &[], Some(3), 2, 11, 4),
                Ok(expected),
                "{source}"
            );
        }
    }

    #[test]
    fn converts_boolean_and_enum_fields_in_a_verified_record() {
        use loom_substrait_scan::record::{verify_input, Value};
        use prost::Message;

        let (_, mut plan) = super::super::schema(
            r#"
meta: { id: packet }
seq:
  - { id: flag, type: b1 }
  - { id: code, type: b7, enum: status }
enums:
  status: { 3: ready }
instances:
  score:
    value: flag.to_i * 10 + code.to_i + (code == status::ready).to_i + status::ready.to_i()
"#,
        )
        .unwrap();
        plan.execution_behavior = None;
        let input = verify_input(&plan.encode_to_vec()).unwrap();
        for (byte, score) in [(0x83, 17), (0x02, 5)] {
            let mut rows = vec![];
            input
                .visit(&[byte], 1, 0, |row| {
                    rows.push(row[2].clone());
                    Ok(())
                })
                .unwrap();
            assert_eq!(rows, [Value::Int(score)]);
        }
    }

    #[test]
    fn resolver_sees_whole_paths_and_can_specialize_loop_variables() {
        let expr = parse(
            "_parent.rows[1].code == kind::ok and _.flag ? _ + _index : 0",
            &|id| {
                Some(RecordTerm {
                    kind: Some(match id {
                        "_parent.rows[1].code" => Kind::Field(0),
                        "kind::ok" => Kind::Integer(3),
                        "_.flag" => Kind::Field(1),
                        "_" => Kind::Field(2),
                        "_index" => Kind::Integer(4),
                        _ => return None,
                    }),
                })
            },
        )
        .unwrap();
        assert_eq!(
            verify(&expr, &[Some(Int), Some(Bool), Some(Int)], None, false),
            Ok(Int)
        );
        assert_eq!(
            eval(&expr, &[Some(3), Some(1), Some(5)], None, 0, 0, 0),
            Ok(9)
        );
    }

    #[test]
    fn rejects_invalid_or_unbounded_input() {
        let plus_bool = parse("+true", &|_| None).unwrap();
        assert!(verify(&plus_bool, &[], None, false).is_err());
        for bad in [
            "",
            "3 4",
            "1 +",
            "()",
            "(1",
            "1)",
            "1 < 2 < 3",
            "true ? 1",
            "1 == not true",
            "!",
            "0x",
            "0b12",
            "012",
            "1.5",
            "0x8000000000000000",
            "-9223372036854775809",
            "missing",
            "_io.pos()",
            "false.to_i(10)",
            "(true).foo",
            "1 && 2",
            "'s'",
            "é",
            "x[]",
            "x[01]",
            "x[1",
            "x[_index]",
            "x.",
            "x::",
            "x..y",
        ] {
            assert!(parse(bad, &|_| None).is_err(), "{bad}");
        }
        for bad in [
            format!("{}1{}", "(".repeat(33), ")".repeat(33)),
            format!("{}1", "~".repeat(33)),
            format!("{}1", "1+".repeat(64)),
            format!("{}1", " ".repeat(MAX_BYTES)),
        ] {
            assert!(parse(&bad, &|_| None).is_err());
        }
    }
}
