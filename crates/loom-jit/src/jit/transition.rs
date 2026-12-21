//! A transition is one checked row of BIGINT inputs and multiple BIGINT
//! results. Each projection reads only the preceding projection's outputs.
//! State, grants and publication of effects belong to the runtime.
use super::*;
use substrait_prost::{
    expression::{field_reference::RootType, literal::LiteralType, Literal, RexType},
    rel_common::EmitKind,
};
use SlotType::{BigInt, Boolean};

pub struct TransitionKernel {
    kernel: Kernel,
}

impl TransitionKernel {
    pub fn lower(plan: &[u8]) -> Result<Self> {
        let checked = loom_decode::validate_plan(plan, 0).map_err(anyhow::Error::msg)?;
        let plan = checked.plan();
        ensure!(
            plan.relations.len() == 1
                && plan.advanced_extensions.is_none()
                && plan.expected_type_urls.is_empty()
                && plan.parameter_bindings.is_empty()
                && plan.type_aliases.is_empty()
                && plan.named_lambdas.is_empty(),
            "expected a single, self-contained transition root"
        );
        let q = Query::from_checked(checked.into(), None, None);
        let width = q.checked.output_types().len();
        ensure!(
            (1..=16).contains(&width) && q.checked.output_types().iter().all(required_i64),
            "expected 1..=16 required BIGINT transition outputs"
        );
        let root = q
            .checked
            .root()
            .input
            .as_ref()
            .context("missing transition input")?;
        let arity = shape(&q, root, 0)?.0;
        let kernel = preflight_with(&q, true, true)?;
        ensure!(
            matches!(kernel.layout, Layout::Words(n) if n == arity)
                && !kernel.aggregate
                && !kernel.post
                && kernel.width == width
                && kernel.types.iter().all(|t| *t == BigInt)
                && kernel.types.len() == width
                && kernel.row_stride == 1 + 2 * width,
            "invalid transition output layout"
        );
        Ok(Self { kernel })
    }

    pub fn arity(&self) -> usize {
        match self.kernel.layout {
            Layout::Words(n) => n,
            _ => unreachable!("checked transition layout"),
        }
    }

    pub fn width(&self) -> usize {
        self.kernel.width
    }

    pub fn scratch_bytes(&self) -> usize {
        self.kernel.row_stride * size_of::<i64>()
    }

    /// Return the JIT cache status. Leave all caller outputs intact on failure.
    pub fn run(&self, input: &[i64], output: &mut [i64]) -> Result<bool> {
        ensure!(
            input.len() == self.arity() && output.len() == self.width(),
            "invalid transition row shape"
        );
        // SAFETY: Layout::Words reads exactly one row of arity aligned i64s.
        // The checked input remains borrowed throughout the synchronous call.
        let bytes =
            unsafe { std::slice::from_raw_parts(input.as_ptr().cast::<u8>(), size_of_val(input)) };
        let mut scratch = vec![0; self.kernel.row_stride];
        let hit = engine::invoke(&self.kernel, &Source::Words(bytes), 1, &mut scratch, 0)?;
        let fields = scratch[1..].chunks_exact(2);
        ensure!(
            scratch[0] == 1 && fields.clone().all(|pair| pair[1] == 1),
            "filtered or null transition result"
        );
        for (out, pair) in output.iter_mut().zip(fields) {
            *out = pair[0];
        }
        Ok(hit)
    }
}

fn required_i64(ty: &Type) -> bool {
    matches!(&ty.kind, Some(Kind::I64(t)) if t.nullability == Nullability::Required as i32 && t.type_variation_reference == 0)
}

// Return the width at the input and at this stage. The emitter replaces
// VALUES with host words and drops input columns at every Project. Check
// that the entire plan has exactly those semantics before generating IR.
fn shape(q: &Query, rel: &Rel, depth: usize) -> Result<(usize, usize)> {
    match rel
        .rel_type
        .as_ref()
        .context("missing transition relation")?
    {
        R::Project(p) if depth < 24 => {
            let n = p.expressions.len();
            ensure!(
                (1..=16).contains(&n) && p.advanced_extension.is_none(),
                "invalid transition project"
            );
            let (arity, previous) = shape(
                q,
                p.input.as_deref().context("missing project input")?,
                depth + 1,
            )?;
            let common = p.common.as_ref().context("missing project layout")?;
            let Some(EmitKind::Emit(emit)) = &common.emit_kind else {
                bail!("missing transition emit")
            };
            ensure!(
                common.hint.is_none()
                    && common.advanced_extension.is_none()
                    && common.rel_anchor.is_none()
                    && emit
                        .output_mapping
                        .iter()
                        .copied()
                        .eq(previous as i32..(previous + n) as i32),
                "invalid transition emit"
            );
            for e in &p.expressions {
                check_expr(q, e, previous, BigInt)?;
            }
            Ok((arity, n))
        }
        R::Read(r) if depth > 0 => {
            ensure!(
                r.common.is_none()
                    && r.filter.is_none()
                    && r.best_effort_filter.is_none()
                    && r.projection.is_none()
                    && r.advanced_extension.is_none(),
                "unsupported transition read"
            );
            let Some(ReadType::VirtualTable(values)) = &r.read_type else {
                bail!("expected transition VALUES")
            };
            let schema = r
                .base_schema
                .as_ref()
                .context("missing transition schema")?;
            let row = schema
                .r#struct
                .as_ref()
                .context("missing transition struct")?;
            let n = row.types.len();
            ensure!(
                (1..=32).contains(&n)
                    && schema.names.len() == n
                    && row.nullability == Nullability::Required as i32
                    && row.type_variation_reference == 0
                    && row.types.iter().all(required_i64),
                "expected 1..=32 required BIGINT transition inputs"
            );
            let zero = RexType::Literal(Literal {
                literal_type: Some(LiteralType::I64(0)),
                ..Default::default()
            });
            ensure!(
                matches!(values.expressions.as_slice(), [v] if v.fields.len() == n
                     && v.fields.iter().all(|f| f.rex_type.as_ref() == Some(&zero))),
                "expected one zero transition placeholder row"
            );
            Ok((n, n))
        }
        _ => bail!("expected 1..=24 transition projects over VALUES"),
    }
}

// The wire verifier has checked Substrait typing. Restrict every subtree,
// including inactive branches, to the word ABI and checked integer operations.
fn check_expr(q: &Query, expr: &Expression, columns: usize, expected: SlotType) -> Result<()> {
    match expr
        .rex_type
        .as_ref()
        .context("missing transition expression")?
    {
        RexType::Selection(s) if expected == BigInt => {
            ensure!(
                matches!(s.root_type, Some(RootType::RootReference(_))) && index(expr)? < columns,
                "invalid transition field"
            );
        }
        RexType::Literal(l) => {
            ensure!(
                !l.nullable
                    && l.type_variation_reference == 0
                    && matches!(
                        (&l.literal_type, expected),
                        (Some(LiteralType::I64(_)), BigInt)
                            | (Some(LiteralType::Boolean(_)), Boolean)
                    ),
                "invalid transition literal"
            );
        }
        RexType::IfThen(c) if !c.ifs.is_empty() => {
            for arm in &c.ifs {
                check_expr(
                    q,
                    arm.r#if.as_ref().context("missing condition")?,
                    columns,
                    Boolean,
                )?;
                check_expr(
                    q,
                    arm.then.as_ref().context("missing branch")?,
                    columns,
                    expected,
                )?;
            }
            check_expr(
                q,
                c.r#else.as_deref().context("missing ELSE")?,
                columns,
                expected,
            )?;
        }
        RexType::ScalarFunction(f) => {
            let sig = q.signature(f.function_reference)?;
            let (input, result) = match sig {
                "add:i64_i64" | "subtract:i64_i64" | "multiply:i64_i64" | "least:any"
                | "greatest:any" => (BigInt, BigInt),
                "equal:any_any" | "not_equal:any_any" | "lt:any_any" | "lte:any_any"
                | "gt:any_any" | "gte:any_any" => (BigInt, Boolean),
                "and:bool" | "or:bool" | "not:bool" => (Boolean, Boolean),
                _ => bail!("unsupported transition function"),
            };
            let ty = f.output_type.as_ref().context("missing function output")?;
            let required = match &ty.kind {
                Some(Kind::Bool(t)) if result == Boolean => {
                    t.nullability == Nullability::Required as i32 && t.type_variation_reference == 0
                }
                _ => result == BigInt && required_i64(ty),
            };
            let nargs = if sig == "not:bool" { 1 } else { 2 };
            ensure!(
                required && result == expected && f.arguments.len() == nargs,
                "invalid transition signature"
            );
            ensure!(
                if sig.ends_with(":i64_i64") {
                    matches!(f.options.as_slice(), [o] if o.name == "overflow" && o.preference == ["ERROR"])
                } else {
                    f.options.is_empty()
                },
                "invalid transition options"
            );
            for arg in &f.arguments {
                check_expr(q, argument(arg)?, columns, input)?;
            }
        }
        _ => bail!("unsupported transition expression"),
    }
    Ok(())
}

#[cfg(test)]
mod tests;
