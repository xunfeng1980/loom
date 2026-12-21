use super::*;
use expand_rel::expand_field::FieldType;
use set_rel::SetOp;

fn combine(emit: Emit, pieces: Vec<Query>, op: SetOp) -> Result<Query> {
    let mut items = pieces.into_iter();
    let first = items.next().ok_or("missing set input")?;
    let mut types = first.types;
    let mut parts = vec![first.fragment];
    for q in items {
        if q.types.len() != types.len() {
            return Err("set column count mismatch".into());
        }
        for (a, b) in types.iter_mut().zip(q.types) {
            same_type(a, &b)?;
            let nullable = match op {
                SetOp::IntersectionMultiset | SetOp::IntersectionMultisetAll => {
                    expr::nullable(a)? && expr::nullable(&b)?
                }
                SetOp::UnionDistinct | SetOp::UnionAll => expr::nullable(a)? || expr::nullable(&b)?,
                _ => expr::nullable(a)?,
            };
            if expr::nullable(a)? != nullable {
                *a = b
            }
        }
        parts.push(q.fragment);
    }
    let fragment = emit(Step::Set(&parts, op))?;
    check_len(fragment.len())?;
    Ok(Query::known(fragment, types))
}

impl Planner<'_> {
    pub(super) fn set(&mut self, x: &SetRel) -> Result<Query> {
        if x.inputs.len() < 2 || x.inputs.len() > 256 {
            return Err("expected 2..256 set inputs".into());
        }
        let mut size = 0;
        let mut inputs = x
            .inputs
            .iter()
            .enumerate()
            .map(|(i, r)| {
                let q = self
                    .rel(Some(r))
                    .map_err(|e| format!("set.inputs[{i}]: {e}"))?;
                size += q.fragment.len();
                check_len(size)?;
                Ok(q)
            })
            .collect::<Result<Vec<_>>>()?;
        let op = match x.op() {
            SetOp::UnionAll
            | SetOp::UnionDistinct
            | SetOp::IntersectionMultiset
            | SetOp::IntersectionMultisetAll
            | SetOp::MinusPrimary
            | SetOp::MinusPrimaryAll => x.op(),
            SetOp::IntersectionPrimary | SetOp::MinusMultiset => {
                let (op, sec) = if x.op() == SetOp::IntersectionPrimary {
                    (SetOp::IntersectionMultiset, SetOp::UnionDistinct)
                } else {
                    (SetOp::MinusPrimary, SetOp::IntersectionMultiset)
                };
                let first = inputs.remove(0);
                return combine(
                    self.functions.emit,
                    vec![first, combine(self.functions.emit, inputs, sec)?],
                    op,
                );
            }
            _ => return Err("missing set operation".into()),
        };
        combine(self.functions.emit, inputs, op)
    }

    pub(super) fn group(&mut self, x: &AggregateRel, alias: &str) -> Result<Query> {
        let q = self.rel(x.input.as_deref())?;
        let cols = q.cols(alias, self.functions.emit)?;
        check_width(x.grouping_expressions.len() + x.measures.len())?;
        if (x.groupings.is_empty() && x.measures.is_empty()) || x.groupings.len() > 128 {
            return Err("invalid grouping set count".into());
        }
        let keys = x
            .grouping_expressions
            .iter()
            .map(|e| self.eval(e, &cols, &x.common))
            .collect::<Result<Vec<_>>>()?;
        let mut measures = vec![];
        for (i, m) in x.measures.iter().enumerate() {
            let a = m.measure.as_ref().ok_or("missing aggregate measure")?;
            for arg in &a.arguments {
                if let Some(function_argument::ArgType::Value(e)) = &arg.arg_type {
                    self.prepare(e, &cols, &x.common)?
                }
            }
            for e in a.sorts.iter().filter_map(|s| s.expr.as_ref()) {
                self.prepare(e, &cols, &x.common)?;
            }
            if let Some(filter) = &m.filter {
                self.prepare(filter, &cols, &x.common)?
            }
            measures.push(
                self.functions
                    .agg(a, &cols, m.filter.as_ref())
                    .map_err(|e| format!("measure[{i}]: {e}"))?,
            );
        }
        // A separate projection per grouping set preserves *ordinal* identity
        // even if two sets are identical. GROUPING_ID alone cannot do this.
        let mut seen = HashSet::new();
        let mut branches = vec![];
        let mut bytes = 0;
        for n in 0..x.groupings.len().max(1) {
            let mut refs = HashSet::new();
            let mut parts = vec![];
            if let Some(set) = x.groupings.get(n) {
                for &idx in &set.expression_references {
                    let idx = idx as usize;
                    let key = keys.get(idx).ok_or("grouping index out of range")?;
                    if !refs.insert(idx) {
                        return Err("duplicate grouping key".into());
                    }
                    seen.insert(idx);
                    parts.push(key.fragment.clone());
                }
            }
            let mut result = vec![];
            for (i, k) in keys.iter().enumerate() {
                result.push(if refs.contains(&i) {
                    k.clone()
                } else {
                    Expr {
                        fragment: (self.functions.emit)(Step::Null(&k.ty))?,
                        ty: expr::make_nullable(&k.ty)?,
                    }
                });
            }
            result.extend(measures.clone());
            if x.groupings.len() > 1 {
                result.push(Expr {
                    fragment: (self.functions.emit)(Step::Ordinal(n, false))?,
                    ty: Type {
                        kind: Some(ty::Kind::I32(ty::I32 {
                            nullability: ty::Nullability::Required as i32,
                            ..Default::default()
                        })),
                    },
                })
            }
            let branch = Query::select(
                self.functions.emit,
                result,
                (self.functions.emit)(Step::Group(alias, &parts))?,
            )?;
            bytes += branch.fragment.len();
            check_len(bytes)?;
            branches.push(branch);
        }
        if seen.len() != keys.len() {
            return Err("unused grouping expression".into());
        }
        let mut result = combine(self.functions.emit, branches, SetOp::UnionAll)?;
        result.fragment =
            (self.functions.emit)(Step::Bind(alias, &q.fragment, &result.fragment, false))?;
        Ok(result)
    }

    pub(super) fn expand(&mut self, x: &ExpandRel, alias: &str) -> Result<Query> {
        let q = self.rel(x.input.as_deref())?;
        let cols = q.cols(alias, self.functions.emit)?;
        if x.fields.len() > cols.len() {
            return Err("too many expand fields".into());
        }
        let mut fields = vec![];
        let mut count = 0;
        for field in &x.fields {
            let (switch, values) = match field
                .field_type
                .as_ref()
                .ok_or("missing expand field type")?
            {
                FieldType::ConsistentField(e) => (false, vec![self.eval(e, &cols, &x.common)?]),
                FieldType::SwitchingField(s) => {
                    if s.duplicates.is_empty() {
                        return Err("empty switching field".into());
                    }
                    count = count.max(s.duplicates.len());
                    (
                        true,
                        s.duplicates
                            .iter()
                            .map(|e| self.eval(e, &cols, &x.common))
                            .collect::<Result<_>>()?,
                    )
                }
            };
            fields.push((switch, values));
        }
        if count == 0 || count > 128 {
            return Err("invalid ExpandRel duplicate count".into());
        }
        let mut bytes = 0;
        let mut copies = vec![];
        for i in 0..count {
            let mut row = vec![];
            for (switch, values) in &fields {
                if let Some(v) = values.get(if *switch { i } else { 0 }) {
                    row.push(v.clone());
                } else {
                    row.push(Expr {
                        fragment: (self.functions.emit)(Step::Null(&values[0].ty))?,
                        ty: expr::make_nullable(&values[0].ty)?,
                    });
                }
            }
            row.extend_from_slice(&cols[fields.len()..]);
            row.push(Expr {
                fragment: (self.functions.emit)(Step::Ordinal(i, true))?,
                ty: Type {
                    kind: Some(ty::Kind::I64(ty::I64 {
                        nullability: ty::Nullability::Required as i32,
                        ..Default::default()
                    })),
                },
            });
            let branch = Query::select(
                self.functions.emit,
                row,
                (self.functions.emit)(Step::Expand(alias))?,
            )?;
            bytes += branch.fragment.len();
            check_len(bytes)?;
            copies.push(branch);
        }
        let mut result = combine(self.functions.emit, copies, SetOp::UnionAll)?;
        result.fragment =
            (self.functions.emit)(Step::Bind(alias, &q.fragment, &result.fragment, true))?;
        Ok(result)
    }
}
