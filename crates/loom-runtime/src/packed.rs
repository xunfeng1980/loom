//! Packed, non-nullable NamedTable input shared by native hosts.
use crate::{
    proto::{
        r#type::{Kind, Nullability},
        read_rel::ReadType,
    },
    record::{
        record_field::Kind as Field, record_input::Repeat, record_term::Kind as Term, RecordExpr,
        RecordField, RecordInput, RecordOp, RecordTerm,
    },
    Error, HostCatalog, HostPolicy, PhysicalInput, Program, Result,
};

fn compare_one(operand: Term, op: RecordOp) -> RecordExpr {
    RecordExpr {
        terms: [operand, Term::Integer(1), Term::Op(op.into())]
            .into_iter()
            .map(|kind| RecordTerm { kind: Some(kind) })
            .collect(),
    }
}

impl Program {
    /// Interpret only the validated base schema. Callers must still provide
    /// the exact table name and bind the resulting catalog for every run.
    pub fn packed_named_layout(&self) -> Result<RecordInput> {
        let read = self.source_read()?;
        if !matches!(read.read_type, Some(ReadType::NamedTable(_))) {
            return Err(Error::bind(
                "invalid_binding",
                "table_name requires a program whose source is NamedTable",
            ));
        }
        let schema = read
            .base_schema
            .as_ref()
            .ok_or_else(|| Error::bind("invalid_binding", "NamedTable has no base schema"))?;
        let fields = schema
            .r#struct
            .as_ref()
            .ok_or_else(|| Error::bind("invalid_binding", "NamedTable has no struct schema"))?;
        if fields.types.is_empty() || fields.types.len() != schema.names.len() {
            return Err(Error::bind(
                "invalid_binding",
                "NamedTable schema is empty or ragged",
            ));
        }
        let mut row = Vec::with_capacity(fields.types.len());
        let mut hidden_id = 0;
        for (name, ty) in schema.names.iter().zip(&fields.types) {
            let (kind, nullability) = match ty.kind.as_ref() {
                Some(Kind::Bool(t)) => (Field::Value, t.nullability),
                Some(Kind::I32(t)) => (Field::S4le, t.nullability),
                Some(Kind::I64(t)) => (Field::S8le, t.nullability),
                Some(Kind::Fp32(t)) => (Field::F4le, t.nullability),
                Some(Kind::Fp64(t)) => (Field::F8le, t.nullability),
                _ => return Err(Error::bind(
                    "unsupported_layout",
                    "NamedTable direct input supports only Bool/I32/I64/Fp32/Fp64 scalar fields",
                )),
            };
            if nullability != Nullability::Required as i32 {
                return Err(Error::bind(
                    "unsupported_layout",
                    "NamedTable direct input does not define a nullable wire representation",
                ));
            }
            let mut field = RecordField {
                name: name.clone(),
                kind: kind as i32,
                ..Default::default()
            };
            if kind == Field::Value {
                // The host supplies one canonical 0/1 byte. Validate it even
                // when the Boolean output is projected away. A bare U1
                // would expose an I32 instead of the declared Boolean.
                let hidden = loop {
                    let candidate = format!("_loom_bool{hidden_id}");
                    hidden_id += 1;
                    if !schema
                        .names
                        .iter()
                        .any(|n| n.eq_ignore_ascii_case(&candidate))
                    {
                        break candidate;
                    }
                };
                let index = row.len() as u32;
                row.push(RecordField {
                    name: hidden,
                    kind: Field::U1 as i32,
                    hidden: true,
                    valid: Some(compare_one(
                        Term::Op(RecordOp::Current.into()),
                        RecordOp::Le,
                    )),
                    ..Default::default()
                });
                field.value = Some(compare_one(Term::Field(index), RecordOp::Eq));
            }
            row.push(field);
        }
        Ok(RecordInput {
            row,
            repeat: Repeat::Eos as i32,
            ..Default::default()
        })
    }

    /// Build a fresh host grant. The plan never selects an ambient catalog.
    pub fn packed_named_catalog(
        &self,
        name: &str,
        bytes: &[u8],
        policy: &HostPolicy,
    ) -> Result<HostCatalog> {
        self.authorize(policy)?;
        let parts: Vec<_> = name.split('.').map(str::to_owned).collect();
        if parts.iter().any(String::is_empty) {
            return Err(Error::bind(
                "invalid_binding",
                "table_name must contain non-empty dot-separated UTF-8 name parts",
            ));
        }
        let layout = self.packed_named_layout()?;
        let physical = PhysicalInput::record(&layout, bytes.to_vec())?;
        let mut catalog = HostCatalog::new().with_policy(policy.clone());
        catalog.insert_named(parts, physical);
        Ok(catalog)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        builder::{self, PlanBuilder},
        proto::{r#type as ty, Type},
    };
    use prost::Message;

    fn named(nullability: Nullability) -> Program {
        let flag = Type {
            kind: Some(Kind::Bool(ty::Boolean {
                nullability: nullability as i32,
                ..Default::default()
            })),
        };
        let columns = vec!["_loom_bool0".into(), "active".into()];
        let read = builder::named(
            vec!["db".into(), "sensor".into()],
            builder::schema(columns.clone(), vec![flag.clone(), flag]),
        );
        let plan = PlanBuilder::new().root(read, columns);
        Program::load(&plan.encode_to_vec()).unwrap()
    }

    #[test]
    fn packed_table_requires_a_name_non_nullable_layout_and_a_decoder_grant() {
        let program = named(Nullability::Required);
        let policy = HostPolicy::portable();
        let bind = |name: &str, policy: &HostPolicy| {
            let catalog = program.packed_named_catalog(name, &[], policy)?;
            program.bind(&catalog).map(|_| ())
        };
        bind("db.sensor", &policy).unwrap();
        assert_eq!(bind("sensor", &policy).unwrap_err().code(), "missing_table");
        assert_eq!(
            bind("db..sensor", &policy).unwrap_err().code(),
            "invalid_binding"
        );
        assert_eq!(
            bind("db.sensor", &HostPolicy::only(&[]).unwrap())
                .unwrap_err()
                .code(),
            "policy_denied"
        );
        assert_eq!(
            named(Nullability::Nullable)
                .packed_named_layout()
                .unwrap_err()
                .code(),
            "unsupported_layout"
        );
    }

    #[cfg(feature = "jit")]
    #[test]
    fn packed_booleans_consume_one_canonical_byte_even_in_adjacent_columns() {
        use crate::{Cell, RunLimits};
        let program = named(Nullability::Required);
        let execute = |data: &[u8]| {
            let catalog =
                program.packed_named_catalog("db.sensor", data, &HostPolicy::portable())?;
            program.run(&catalog, &RunLimits::default())
        };
        assert_eq!(
            execute(&[0, 1, 1, 0]).unwrap(),
            vec![
                vec![Cell::Bool(false), Cell::Bool(true)],
                vec![Cell::Bool(true), Cell::Bool(false)]
            ]
        );
        assert!(execute(&[0, 1, 1, 2]).is_err());
        assert!(execute(&[1, 0xff]).is_err());
        assert!(execute(&[0]).is_err());
    }
}
