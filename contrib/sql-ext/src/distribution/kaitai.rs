//! Compile bounded Kaitai layouts to anonymous, verified Substrait reads.
//! A final repeated field supplies rows, preceding fields supply shared header
//! values. A sequence without such a field describes a single record.
mod expression;
mod imports;
mod predicate;
mod primitive;
mod repeat;
mod types;
mod yaml;

use self::{
    predicate::{and, combine, single, Usage},
    types::{Class, Definitions},
    yaml::Node,
};
use anyhow::{bail, ensure, Context, Result};
use loom_substrait_scan::{
    program::{encode_input, Op},
    record::{
        encode, record_field::Kind, record_input::Repeat, record_term::Kind as Term, RecordExpr,
        RecordField, RecordInput, RecordOp, RecordTerm,
    },
};
use prost::Message;
use std::collections::{BTreeMap, BTreeSet};
use substrait_prost::{
    execution_behavior::VariableEvaluationMode, plan_rel, ExecutionBehavior, Plan,
};
use yaml_rust2::Yaml;

/// Byte budgets for one KSY file and the complete, caller-authorized bundle.
pub const MAX_KSY: usize = 128 * 1024;
pub const MAX_BUNDLE: usize = 512 * 1024;
pub const MAX_IMPORTS: usize = 32;

/// Compile a standalone KSY program. The schema and input paths are never
/// embedded in the distributed artifact.
pub fn compile(source: &str) -> Result<Vec<u8>> {
    super::finish(schema(source)?.1)
}

pub(crate) fn schema(source: &str) -> Result<(String, Plan)> {
    schema_with_imports(source, &BTreeMap::new())
}

/// Resolve KSY imports only from logical names explicitly supplied by the
/// producer host. No access to paths, network or runtime inputs is required.
pub fn compile_with_imports(
    source: &str,
    imports: &BTreeMap<String, String>,
    sql: Option<&str>,
) -> Result<Vec<u8>> {
    let schema = schema_with_imports(source, imports)?;
    super::finish(match sql {
        Some(query) => crate::frontend::build_with_schema(query, schema)?,
        None => schema.1,
    })
}

fn schema_with_imports(source: &str, imports: &BTreeMap<String, String>) -> Result<(String, Plan)> {
    let doc = yaml::parse(source).context("invalid Kaitai schema")?;
    let id = doc["meta"]["id"]
        .id()
        .context("missing or invalid meta.id")?;
    let dependencies = imports::resolve(&doc, source.len(), imports)?;
    let mut defs = Definitions::default();
    for (name, body) in &dependencies {
        ensure!(name != id, "Kaitai import shadows root {id}");
        defs.define(name.clone(), body, Default::default())
            .with_context(|| format!("invalid Kaitai import {name}"))?;
    }
    defs.define(id.to_owned(), &doc, Default::default())?;
    let root = defs.class("", id)?;
    let layout = Lower::new(&defs).layout(root)?;
    let simple = simple_read(&layout);
    let bytes = match simple {
        Some(op) => encode_input(&[op], &[op]),
        None => encode(&layout),
    }
    .map_err(anyhow::Error::msg)?;
    let mut plan = Plan::decode(bytes.as_slice())?;
    plan.execution_behavior = Some(ExecutionBehavior {
        variable_eval_mode: VariableEvaluationMode::PerPlan as i32,
    });
    if simple.is_some() {
        let Some(plan_rel::RelType::Root(root)) =
            plan.relations.first_mut().and_then(|r| r.rel_type.as_mut())
        else {
            bail!("missing DecodeInput root")
        };
        root.names = vec![layout.row[0].name.clone()];
    }
    Ok((id.to_owned(), plan))
}

// Elide only a parsed literal. Even an always-true compound expression can
// require grants or fail while evaluating its operands.
fn literal_true(expr: &RecordExpr) -> bool {
    expr.terms
        == [RecordTerm {
            kind: Some(Term::Op(RecordOp::True.into())),
        }]
}

// Canonicalize equivalent one-column EOS reads before choosing a wire type.
// Match the entire field so no other option can disappear in the fold.
fn simple_read(layout: &RecordInput) -> Option<Op> {
    let [field] = layout.row.as_slice() else {
        return None;
    };
    if layout.repeat() != Repeat::Eos
        || !layout.prefix.is_empty()
        || *field
            != (RecordField {
                name: field.name.clone(),
                kind: field.kind,
                valid: field.valid.as_ref().filter(|e| literal_true(e)).cloned(),
                ..Default::default()
            })
    {
        return None;
    }
    match field.kind() {
        Kind::S1 => Some(Op::ReadI8),
        Kind::U1 => Some(Op::ReadU8),
        Kind::S2le => Some(Op::ReadI16Le),
        Kind::S4le => Some(Op::ReadI32Le),
        _ => None,
    }
}

// Source paths and output names are separate. A repeated user type exposes its
// members directly in SQL, but _.member still resolves against the row object.
#[derive(Clone)]
struct Scope<'a> {
    class: &'a Class<'a>,
    // An imported type has its own _root, independent of the enclosing KSY.
    root: String,
    path: String,
    prefix: String,
    index: Option<Term>,
}

struct Slot {
    path: String,
    name: String,
    when: Option<RecordExpr>,
    is_row: bool,
}

struct Lower<'a> {
    defs: &'a Definitions<'a>,
    fields: BTreeMap<String, u32>,
    out: Vec<RecordField>,
    active: BTreeSet<&'a str>,
    evaluating: BTreeSet<String>,
    explicit_eof: bool,
}

impl<'a> Lower<'a> {
    fn new(defs: &'a Definitions<'a>) -> Self {
        Self {
            defs,
            fields: BTreeMap::new(),
            out: Vec::new(),
            active: BTreeSet::new(),
            evaluating: BTreeSet::new(),
            explicit_eof: false,
        }
    }

    fn push(&mut self, path: Option<String>, field: RecordField) -> Result<u32> {
        ensure!(
            self.out.len() < 128,
            "Kaitai type expansion exceeds 128 fields"
        );
        let idx = self.out.len() as u32;
        if let Some(path) = path {
            ensure!(
                self.fields.insert(path, idx).is_none(),
                "duplicate Kaitai path"
            );
        }
        self.out.push(field);
        Ok(idx)
    }

    fn layout(mut self, class: &'a Class<'a>) -> Result<RecordInput> {
        let mut scope = Scope {
            class,
            root: String::new(),
            path: String::new(),
            prefix: String::new(),
            index: None,
        };
        self.active.insert(&class.name);
        let seq = class.seq;
        let row = seq.last().filter(|f| f["repeat"].present());
        self.sequence(&scope, &seq[..seq.len() - usize::from(row.is_some())])?;
        let mut layout = RecordInput {
            repeat: Repeat::Once.into(),
            ..Default::default()
        };
        if let Some(row) = row {
            let mode = row["repeat"].string()?;
            let id = row["id"].id().context("repeated row requires an id")?;
            let mut count = None;
            layout.repeat = match mode {
                "expr" => {
                    let mut n = self.expr(&scope, &row["repeat-expr"], Usage::Normal)?;
                    if let Some(mut when) = self.guard(&scope, row)? {
                        when.terms.extend(n.terms);
                        n = combine(when, single(Term::Integer(0)), RecordOp::Choose)?;
                    }
                    count = Some(n);
                    Repeat::Count
                }
                "eos" | "until" => {
                    ensure!(
                        self.guard(&scope, row)?.as_ref().is_none_or(literal_true),
                        "conditional repeat requires repeat: expr"
                    );
                    if mode == "eos" {
                        Repeat::Eos
                    } else {
                        Repeat::Until
                    }
                }
                _ => bail!("unsupported repeat {mode}"),
            }
            .into();
            layout.count = count;
            let prefix_len = self.out.len();
            scope.index = Some(Term::Op(RecordOp::Index.into()));
            let slot = Slot {
                path: id.to_owned(),
                name: id.to_owned(),
                when: None,
                is_row: true,
            };
            self.field(&scope, row, slot)?;
            if mode == "until" {
                layout.until = Some(self.expr(&scope, &row["repeat-until"], Usage::Until(id))?);
            }
            layout.row = self.out.split_off(prefix_len);
            layout.prefix = self.out;
        } else {
            layout.row = self.out;
        }
        // Kaitai's isEof also checks for bits held by the bit reader.
        ensure!(
            !self.explicit_eof
                || layout
                    .prefix
                    .iter()
                    .chain(&layout.row)
                    .all(|field| field.bits.is_multiple_of(8)),
            "_io.eof requires byte-aligned fields"
        );
        Ok(layout)
    }

    fn sequence(&mut self, scope: &Scope<'a>, seq: &[Yaml]) -> Result<()> {
        for node in seq {
            let id = node["id"]
                .optional_str()?
                .map(str::to_owned)
                .unwrap_or_else(|| format!("_magic_{}", self.out.len()));
            let mut when = self.guard(scope, node)?;
            // An if guards the whole array or switch. Test it before the first
            // element/branch can change _io.pos.
            if node["repeat"].present() || node["type"].as_hash().is_some() {
                when = when
                    .map(|expr| self.capture("if", expr, None))
                    .transpose()?;
            }
            let slot = Slot {
                path: format!("{}{id}", scope.path),
                name: format!("{}{id}", scope.prefix),
                when,
                is_row: false,
            };
            if node["repeat"].present() {
                self.nested_repeat(scope, node, slot)
                    .with_context(|| format!("invalid Kaitai repeat {id}"))?;
            } else {
                self.field(scope, node, slot)
                    .with_context(|| format!("invalid Kaitai field {id}"))?;
            }
        }
        let instances = scope.class.instances;
        if instances.present() {
            for id in instances.map()?.keys() {
                self.instance(scope, id.id()?)?;
            }
        }
        Ok(())
    }

    // Materialize each value once, as soon as it is needed. This permits
    // dependencies on other instances regardless of their declaration order.
    fn instance(&mut self, scope: &Scope<'_>, id: &str) -> Result<()> {
        let path = format!("{}{id}", scope.path);
        if self.fields.contains_key(&path) {
            return Ok(());
        }
        ensure!(
            self.evaluating.len() < 16 && self.evaluating.insert(path.clone()),
            "recursive or deeply nested Kaitai instance {id}"
        );
        let node = &scope.class.instances[id];
        self.enumeration(scope, node)?;
        let declaration = Scope {
            index: None,
            ..scope.clone()
        };
        let value = self.expr(&declaration, &node["value"], Usage::Normal)?;
        let when = self.guard(&declaration, node)?;
        ensure!(
            !std::iter::once(&value)
                .chain(&when)
                .flat_map(|expr| &expr.terms)
                .any(|t| t.kind == Some(Term::Op(RecordOp::Position.into()))),
            "value instances cannot depend on a changing stream position"
        );
        self.evaluating.remove(&path);
        self.push(
            Some(path),
            RecordField {
                name: format!("{}{id}", scope.prefix),
                kind: Kind::Value.into(),
                value: Some(value),
                when,
                ..Default::default()
            },
        )?;
        Ok(())
    }

    fn field(&mut self, scope: &Scope<'a>, node: &Yaml, slot: Slot) -> Result<()> {
        let ty = &node["type"];
        if ty.as_hash().is_some() {
            return self.switch(scope, node, slot, ty);
        }
        self.typed(scope, node, slot, ty.optional_str()?)
    }

    fn typed(
        &mut self,
        scope: &Scope<'a>,
        node: &Yaml,
        slot: Slot,
        ty: Option<&str>,
    ) -> Result<()> {
        let size = node["size"]
            .present()
            .then(|| self.expr(scope, &node["size"], Usage::Normal))
            .transpose()?;
        let size_eos = node["size-eos"].present();
        if size_eos {
            ensure!(
                node["size-eos"].as_bool() == Some(true) && size.is_none(),
                "expected size-eos: true without size"
            );
        }
        for (key, default) in [("consume", true), ("include", false), ("eos-error", true)] {
            if node[key].present() {
                ensure!(
                    (ty == Some("strz") || node["terminator"].present())
                        && node[key].as_bool() == Some(default),
                    "unsupported delimiter option {key}"
                );
            }
        }
        if let Some(mut field) = primitive::primitive(ty, scope.class.defaults, node)? {
            field.hidden = !node["id"].present();
            field.name = slot.name;
            field.when = slot.when;
            // KSC aligns before testing a conditional byte field following
            // packed bits, even when the field itself will not be read.
            if field.when.is_some() && field.bits == 0 && node["type"].as_hash().is_none() {
                field.align = self
                    .out
                    .iter()
                    .rev()
                    .find(|f| f.kind() != Kind::Value)
                    .is_some_and(|f| f.bits != 0);
            }
            if field.contents.is_empty() {
                field.size = size;
            } else if let Some(expr) = size {
                ensure!(
                    expr == single(Term::Integer(field.contents.len() as i64)),
                    "size must equal contents length"
                );
            }
            field.size_eos = size_eos;
            field.valid = self.validate(scope, node)?;
            self.push(Some(slot.path), field)?;
            return Ok(());
        }
        for option in [
            "enum",
            "valid",
            "contents",
            "terminator",
            "encoding",
            "pad-right",
        ] {
            ensure!(
                !node[option].present(),
                "unsupported {option} on a user type"
            );
        }
        let class = self
            .defs
            .class(&scope.class.name, ty.context("missing type")?)?;
        ensure!(
            self.active.len() < 16 && self.active.insert(&class.name),
            "recursive or too deeply nested Kaitai type {}",
            class.name
        );
        // One guarded span per object. The size expression is evaluated in
        // its parent, then the object gets its own bounded stream.
        let start = self.out.len();
        self.push(
            None,
            RecordField {
                name: format!("_group_{start}"),
                kind: Kind::Group.into(),
                hidden: true,
                when: slot.when,
                size,
                size_eos,
                ..Default::default()
            },
        )?;
        let nested = Scope {
            class,
            root: if scope.class.name.split("::").next() == class.name.split("::").next() {
                scope.root.clone()
            } else {
                format!("{}.", slot.path)
            },
            path: format!("{}.", slot.path),
            prefix: if slot.is_row {
                String::new()
            } else {
                format!("{}_", slot.name)
            },
            // A new type cannot see its caller's loop variable.
            index: None,
        };
        self.sequence(&nested, class.seq)?;
        self.out[start].children = (self.out.len() - start - 1) as u32;
        self.active.remove(class.name.as_str());
        Ok(())
    }

    fn capture(
        &mut self,
        label: &str,
        value: RecordExpr,
        when: Option<RecordExpr>,
    ) -> Result<RecordExpr> {
        let index = self.push(
            None,
            RecordField {
                name: format!("_{label}_{}", self.out.len()),
                kind: Kind::Value.into(),
                hidden: true,
                when,
                value: Some(value),
                ..Default::default()
            },
        )?;
        Ok(single(Term::Field(index)))
    }

    fn switch(&mut self, scope: &Scope<'a>, node: &Yaml, slot: Slot, ty: &Yaml) -> Result<()> {
        ty.keys(&["switch-on", "cases"])?;
        let cases = ty["cases"].map()?;
        ensure!(
            !cases.is_empty() && cases.len() <= 32,
            "expected 1..32 switch cases"
        );
        let value = self.expr(scope, &ty["switch-on"], Usage::Normal)?;
        // Capture the discriminator once. A previous branch may advance the cursor.
        let lhs = self.capture("switch", value, slot.when.clone())?;
        let mut seen = std::collections::HashSet::new();
        let mut fallback = slot.when.clone();
        let mut default_ty = None;
        let mut branches = Vec::new();
        for (case, target) in cases {
            let label = case.scalar()?;
            if label == "_" {
                default_ty = Some(target.string()?);
                continue;
            }
            let rhs = self.expr(scope, case, Usage::Normal)?;
            let [RecordTerm {
                kind: Some(constant),
            }] = rhs.terms.as_slice()
            else {
                bail!("switch case requires a constant")
            };
            let suffix = match *constant {
                Term::Integer(n) => label
                    .rsplit_once("::")
                    .map_or_else(|| n.to_string().replace('-', "neg"), |(_, l)| l.to_owned()),
                Term::Op(op) if op == RecordOp::True as i32 => "true".into(),
                Term::Op(op) if op == RecordOp::False as i32 => "false".into(),
                _ => bail!("switch case requires an integer, boolean or enum constant"),
            };
            ensure!(seen.insert(*constant), "duplicate Kaitai switch case");
            let test = combine(lhs.clone(), rhs.clone(), RecordOp::Eq)?;
            branches.push((test.clone(), format!("{}#{suffix}", slot.path)));
            fallback = Some(and(fallback, combine(lhs.clone(), rhs, RecordOp::Ne)?)?);
            self.typed(
                scope,
                node,
                Slot {
                    path: format!("{}#{suffix}", slot.path),
                    name: format!("{}_{suffix}", slot.name),
                    when: Some(and(slot.when.clone(), test)?),
                    is_row: false,
                },
                Some(target.string()?),
            )?;
        }
        if default_ty.is_some() || node["size"].present() || node["size-eos"].present() {
            self.typed(
                scope,
                node,
                Slot {
                    path: format!("{}#default", slot.path),
                    name: format!("{}_default", slot.name),
                    when: fallback,
                    is_row: false,
                },
                default_ty,
            )?;
            // Preserve branch-specific nullable outputs. A subsequent size,
            // guard or validation may also reference the selected integer
            // by the original field's name.
            let integer = |path: &str| {
                let index = *self.fields.get(path)?;
                let field = &self.out[index as usize];
                match field.kind() {
                    Kind::U1
                    | Kind::U2be
                    | Kind::U2le
                    | Kind::U4be
                    | Kind::U4le
                    | Kind::U8be
                    | Kind::U8le
                    | Kind::S1
                    | Kind::S2be
                    | Kind::S2le
                    | Kind::S4be
                    | Kind::S4le
                    | Kind::S8be
                    | Kind::S8le => Some(index),
                    _ => None,
                }
            };
            if let Some(default) = integer(&format!("{}#default", slot.path)) {
                let mut value = single(Term::Field(default));
                for (mut test, path) in branches.into_iter().rev() {
                    let Some(index) = integer(&path) else {
                        return Ok(());
                    };
                    test.terms.extend(single(Term::Field(index)).terms);
                    value = combine(test, value, RecordOp::Choose)?;
                }
                self.push(
                    Some(slot.path),
                    RecordField {
                        name: format!("_selected_{}", self.out.len()),
                        kind: Kind::Value.into(),
                        hidden: true,
                        when: slot.when,
                        value: Some(value),
                        ..Default::default()
                    },
                )?;
            }
        }
        Ok(())
    }
}
