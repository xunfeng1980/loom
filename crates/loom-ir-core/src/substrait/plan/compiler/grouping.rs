use super::*;
use expand_rel::expand_field::FieldType;
use set_rel::SetOp;

fn union_sql(pieces: Vec<Query>, op: &str) -> Result<Query> {
    let mut items = pieces.into_iter();
    let first = items.next().ok_or("missing set input")?;
    let mut types = first.types;
    let mut parts = vec![format!("({})", first.sql)];
    for q in items {
        if q.types.len() != types.len() {
            return Err("set column count mismatch".into());
        }
        for (a, b) in types.iter_mut().zip(q.types) {
            same_type(a, &b)?;
            let nullable = match op {
                "INTERSECT" | "INTERSECT ALL" => expr::nullable(a)? && expr::nullable(&b)?,
                "UNION" | "UNION ALL" => expr::nullable(a)? || expr::nullable(&b)?,
                _ => expr::nullable(a)?,
            };
            if expr::nullable(a)? != nullable {
                *a = b
            }
        }
        parts.push(format!("({})", q.sql));
    }
    let sql = parts.join(&format!(" {op} "));
    check_len(sql.len())?;
    Ok(Query::known(sql, types))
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
                size += q.sql.len();
                check_len(size)?;
                Ok(q)
            })
            .collect::<Result<Vec<_>>>()?;
        let op = match x.op() {
            SetOp::UnionAll => "UNION ALL",
            SetOp::UnionDistinct => "UNION",
            SetOp::IntersectionMultiset => "INTERSECT",
            SetOp::IntersectionMultisetAll => "INTERSECT ALL",
            SetOp::MinusPrimary => "EXCEPT",
            SetOp::MinusPrimaryAll => "EXCEPT ALL",
            SetOp::IntersectionPrimary | SetOp::MinusMultiset => {
                let (op, sec) = if x.op() == SetOp::IntersectionPrimary {
                    ("INTERSECT", "UNION")
                } else {
                    ("EXCEPT", "INTERSECT")
                };
                let first = inputs.remove(0);
                return union_sql(vec![first, union_sql(inputs, sec)?], op);
            }
            _ => return Err("missing set operation".into()),
        };
        union_sql(inputs, op)
    }

    pub(super) fn group(&mut self, x: &AggregateRel, alias: &str) -> Result<Query> {
        let q = self.rel(x.input.as_deref())?;
        let cols = q.cols(alias);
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
                    parts.push(key.sql.clone());
                }
            }
            let mut result = vec![];
            for (i, k) in keys.iter().enumerate() {
                result.push(if refs.contains(&i) {
                    k.clone()
                } else {
                    Expr {
                        sql: format!("NULL::{}", expr::sql_type(&k.ty)?),
                        ty: expr::make_nullable(&k.ty)?,
                    }
                });
            }
            result.extend(measures.clone());
            if x.groupings.len() > 1 {
                result.push(Expr {
                    sql: format!("{n}::INTEGER"),
                    ty: Type {
                        kind: Some(ty::Kind::I32(ty::I32 {
                            nullability: ty::Nullability::Required as i32,
                            ..Default::default()
                        })),
                    },
                })
            }
            let by = if parts.is_empty() {
                "()".to_string()
            } else {
                parts.join(", ")
            };
            let branch = Query::select(
                result,
                format!("FROM __loom_group_{alias} {alias} GROUP BY {by}"),
            )?;
            bytes += branch.sql.len();
            check_len(bytes)?;
            branches.push(branch);
        }
        if seen.len() != keys.len() {
            return Err("unused grouping expression".into());
        }
        let mut result = union_sql(branches, "UNION ALL")?;
        result.sql = format!("WITH __loom_group_{alias} AS ({}) {}", q.sql, result.sql);
        Ok(result)
    }

    pub(super) fn expand(&mut self, x: &ExpandRel, alias: &str) -> Result<Query> {
        let q = self.rel(x.input.as_deref())?;
        let cols = q.cols(alias);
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
                        sql: format!("NULL::{}", expr::sql_type(&values[0].ty)?),
                        ty: expr::make_nullable(&values[0].ty)?,
                    });
                }
            }
            row.extend_from_slice(&cols[fields.len()..]);
            row.push(Expr {
                sql: format!("{i}::BIGINT"),
                ty: Type {
                    kind: Some(ty::Kind::I64(ty::I64 {
                        nullability: ty::Nullability::Required as i32,
                        ..Default::default()
                    })),
                },
            });
            let branch = Query::select(row, format!("FROM __loom_expand_{alias} {alias}"))?;
            bytes += branch.sql.len();
            check_len(bytes)?;
            copies.push(branch);
        }
        let mut result = union_sql(copies, "UNION ALL")?;
        result.sql = format!("WITH __loom_expand_{alias} AS ({}) {}", q.sql, result.sql);
        Ok(result)
    }
}
