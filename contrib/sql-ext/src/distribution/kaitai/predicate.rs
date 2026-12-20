//! Convert Kaitai's expression contexts and validation shorthands to one
//! verified postfix form. Only fields already lowered can be referenced.
use super::{
    expression, types::Enum, yaml::Node, Kind, Lower, RecordExpr, RecordField, RecordOp as Op,
    RecordTerm, Scope, Term,
};
use anyhow::{bail, ensure, Context, Result};
use loom_substrait_scan::record::expression::MAX_TERMS;
use yaml_rust2::Yaml;

pub(super) fn single(kind: Term) -> RecordExpr {
    RecordExpr {
        terms: vec![RecordTerm { kind: Some(kind) }],
    }
}

pub(super) fn combine(mut lhs: RecordExpr, rhs: RecordExpr, op: Op) -> Result<RecordExpr> {
    ensure!(
        lhs.terms.len() + rhs.terms.len() < MAX_TERMS,
        "Kaitai expression too long"
    );
    lhs.terms.extend(rhs.terms);
    lhs.terms.push(RecordTerm {
        kind: Some(Term::Op(op.into())),
    });
    Ok(lhs)
}

pub(super) fn and(lhs: Option<RecordExpr>, rhs: RecordExpr) -> Result<RecordExpr> {
    match lhs {
        Some(lhs) => combine(lhs, rhs, Op::And),
        None => Ok(rhs),
    }
}

fn alternatives(choices: impl Iterator<Item = Result<RecordExpr>>) -> Result<RecordExpr> {
    let mut result = None;
    for rhs in choices {
        let eq = combine(single(Term::Op(Op::Current.into())), rhs?, Op::Eq)?;
        result = Some(match result {
            Some(previous) => combine(previous, eq, Op::Or)?,
            None => eq,
        });
    }
    result.context("empty valid alternatives")
}

#[derive(Clone, Copy)]
pub(super) enum Usage<'a> {
    Normal,
    Validation,
    Until(&'a str),
}

impl Lower<'_> {
    fn resolve(&self, scope: &Scope<'_>, name: &str, usage: Usage<'_>) -> Option<Term> {
        if let Some((en, label)) = name.rsplit_once("::") {
            let values = self.defs.enumeration(&scope.class.name, en)?;
            return values.get(label).copied().map(Term::Integer);
        }
        if name == "_index" {
            return scope.index;
        }
        let mut base = scope.path.as_str();
        let mut key = name;
        if let Some(root) = name.strip_prefix("_root.") {
            key = root;
            base = &scope.root;
        } else if name == "_" || name.starts_with("_.") {
            let Usage::Until(row) = usage else {
                return None;
            };
            let path = format!("{row}{}", &name[1..]);
            return self.fields.get(&path).copied().map(Term::Field);
        } else {
            while let Some(rest) = key.strip_prefix("_parent.") {
                if base == scope.root {
                    return None;
                }
                let path = base.strip_suffix('.')?;
                base = path.rfind('.').map_or("", |i| &path[..=i]);
                key = rest;
            }
        }
        if let Some(field) = key.strip_suffix("._sizeof") {
            let index = *self.fields.get(&format!("{base}{field}"))?;
            return fixed_width(&self.out[index as usize]).map(Term::Integer);
        }
        self.fields
            .get(&format!("{base}{key}"))
            .copied()
            .map(Term::Field)
    }

    pub fn expr(&mut self, scope: &Scope<'_>, node: &Yaml, usage: Usage<'_>) -> Result<RecordExpr> {
        let text = node.scalar()?;
        self.explicit_eof |= text.contains("_io.eof");
        if scope.class.instances.present() {
            for name in expression::names(&text)? {
                if scope.class.instances[name].present() {
                    self.instance(scope, name)?;
                }
            }
        }
        let parsed = expression::parse(&text, &|id| {
            self.resolve(scope, id, usage)
                .map(|kind| RecordTerm { kind: Some(kind) })
        })
        .with_context(|| format!("invalid Kaitai expression {text:?}"))?;
        for term in &parsed.terms {
            if let Some(Term::Op(op)) = term.kind {
                ensure!(
                    op != Op::Current as i32 || matches!(usage, Usage::Validation),
                    "_ outside validation or repeat-until"
                );
                ensure!(
                    op != Op::Index as i32 || scope.index.is_some(),
                    "_index outside repetition"
                );
            }
        }
        Ok(parsed)
    }

    pub fn guard(&mut self, scope: &Scope<'_>, node: &Yaml) -> Result<Option<RecordExpr>> {
        node["if"]
            .present()
            .then(|| self.expr(scope, &node["if"], Usage::Normal))
            .transpose()
    }

    pub fn enumeration(&self, scope: &Scope<'_>, node: &Yaml) -> Result<Option<&Enum>> {
        node["enum"]
            .optional_str()?
            .map(|name| {
                self.defs
                    .enumeration(&scope.class.name, name)
                    .with_context(|| format!("unknown enum {name}"))
            })
            .transpose()
    }

    pub fn validate(&mut self, scope: &Scope<'_>, node: &Yaml) -> Result<Option<RecordExpr>> {
        self.enumeration(scope, node)?;
        let valid = &node["valid"];
        if !valid.present() {
            return Ok(None);
        }
        let mut parse = |rhs| self.expr(scope, rhs, Usage::Normal);
        let mut check = |rhs, op| combine(single(Term::Op(Op::Current.into())), parse(rhs)?, op);
        if valid.as_hash().is_none() {
            return Ok(Some(check(valid, Op::Eq)?));
        }
        valid.keys(&["min", "max", "eq", "expr", "any-of", "in-enum"])?;
        if valid["min"].present() || valid["max"].present() {
            valid.keys(&["min", "max"])?;
            let mut constraints = None;
            for (key, op) in [("min", Op::Ge), ("max", Op::Le)] {
                if valid[key].present() {
                    constraints = Some(and(constraints, check(&valid[key], op)?)?);
                }
            }
            return Ok(constraints);
        }
        ensure!(
            valid.map()?.len() == 1,
            "expected one valid constraint or min/max"
        );
        let expr = if valid["eq"].present() {
            check(&valid["eq"], Op::Eq)?
        } else if valid["expr"].present() {
            self.expr(scope, &valid["expr"], Usage::Validation)?
        } else if valid["any-of"].present() {
            alternatives(
                valid["any-of"]
                    .as_vec()
                    .context("expected a list for any-of")?
                    .iter()
                    .map(parse),
            )?
        } else if valid["in-enum"].as_bool() == Some(true) {
            alternatives(
                self.enumeration(scope, node)?
                    .context("in-enum requires enum")?
                    .values()
                    .map(|&v| Ok(single(Term::Integer(v)))),
            )?
        } else {
            bail!("expected in-enum: true")
        };
        Ok(Some(expr))
    }
}

// _sizeof is the declared byte width, never the post-terminator text length.
fn fixed_width(field: &RecordField) -> Option<i64> {
    use Kind::*;
    Some(match field.kind() {
        U1 | S1 => 1,
        U2le | U2be | S2le | S2be => 2,
        U4le | U4be | S4le | S4be | F4le | F4be => 4,
        U8le | U8be | S8le | S8be | F8le | F8be => 8,
        Bytes if !field.contents.is_empty() => field.contents.len() as i64,
        Bytes | Ascii | Utf8 => {
            let [RecordTerm {
                kind: Some(Term::Integer(n)),
            }] = field.size.as_ref()?.terms.as_slice()
            else {
                return None;
            };
            *n
        }
        _ => return None,
    })
}
