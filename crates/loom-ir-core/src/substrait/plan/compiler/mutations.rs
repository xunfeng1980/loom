//! Validate mutation operands and expose their output schemas to enclosing relations.
use super::*;
use crate::substrait::REQUIRED;
use ddl_rel::{DdlObject, DdlOp};
use write_rel::{CreateMode, OutputMode, WriteOp};

fn named_target(names: &[String]) -> Result<()> {
    if names.is_empty() || names.iter().any(|s| s.is_empty() || s.contains('\0')) {
        return Err("invalid mutation target name".into());
    }
    Ok(())
}

// A value may populate a nullable column, but a nullable expression cannot
// initialize a required one. All nested types must match.
fn assignment(value: &Type, target: &Type) -> Result<()> {
    same_type(value, target)?;
    if expr::nullable(value)? && !expr::nullable(target)? {
        return Err("nullable value in required column".into());
    }
    Ok(())
}

// Relations, unlike scalar assignments, must expose the exact table shape
// after their own emit mappings, including every field's nullability.
fn check_input(path: &str, input: &[Type], table: &[Type]) -> Result<()> {
    if input.len() != table.len() {
        return Err(format!(
            "{path} has {} columns but table_schema has {}",
            input.len(),
            table.len()
        ));
    }
    if let Some(i) = input.iter().zip(table).position(|(a, b)| a != b) {
        return Err(format!("{path} column {i} does not match table_schema"));
    }
    Ok(())
}

impl Planner<'_> {
    fn extension_target(&mut self, target: &ExtensionObject) -> Result<()> {
        let url = any_url(target.detail.as_ref())?;
        self.require(Need::Extension(url.to_owned()));
        Ok(())
    }

    fn mutation_schema(&self, rel: &str, schema: Option<&NamedStruct>) -> Result<Vec<Type>> {
        let schema = schema.ok_or_else(|| format!("missing {rel}.table_schema"))?;
        self.schema(schema)
            .map_err(|e| format!("{rel}.table_schema: {e}"))
    }

    pub(super) fn write(&mut self, x: &WriteRel) -> Result<Query> {
        match x.write_type.as_ref().ok_or("missing WriteRel.write_type")? {
            write_rel::WriteType::NamedTable(t) => named_target(&t.names)?,
            write_rel::WriteType::ExtensionTable(t) => self.extension_target(t)?,
        }
        match x.op() {
            WriteOp::Unspecified => return Err("missing WriteRel.op".into()),
            WriteOp::Ctas => {
                if x.create_mode() == CreateMode::Unspecified {
                    return Err("CTAS requires WriteRel.create_mode".into());
                }
            }
            WriteOp::Insert | WriteOp::Delete | WriteOp::Update => {
                if x.create_mode() != CreateMode::Unspecified {
                    return Err("WriteRel.create_mode requires CTAS".into());
                }
            }
        }
        let input = self
            .rel(x.input.as_deref())
            .map_err(|e| format!("WriteRel.input: {e}"))?;
        // CTAS must supply a schema. Other operations may supply one, and
        // even DELETE must then match the entire record.
        if x.op() == WriteOp::Ctas || x.table_schema.is_some() {
            let types = self.mutation_schema("WriteRel", x.table_schema.as_ref())?;
            check_input("WriteRel.input", &input.types, &types)?;
        }
        match x.output() {
            OutputMode::Unspecified => Err("missing WriteRel.output".into()),
            OutputMode::NoOutput => Ok(Query::statement()),
            OutputMode::ModifiedRecords => Ok(Query::schema(input.types)),
        }
    }

    pub(super) fn update(&mut self, x: &UpdateRel) -> Result<Query> {
        let update_rel::UpdateType::NamedTable(t) = x
            .update_type
            .as_ref()
            .ok_or("missing UpdateRel.update_type")?;
        named_target(&t.names)?;
        let types = self.mutation_schema("UpdateRel", x.table_schema.as_ref())?;
        // All right-hand sides see the original table row, including when
        // another transformation assigns a column they reference.
        let cols = Query::schema(types).cols(&self.alias(), self.functions.emit)?;
        let condition = x
            .condition
            .as_deref()
            .ok_or("missing UpdateRel.condition")?;
        self.eval(condition, &cols, &x.common)
            .and_then(boolean)
            .map_err(|e| format!("UpdateRel.condition: {e}"))?;
        if x.transformations.is_empty() {
            return Err("missing UpdateRel.transformations".into());
        }
        let mut seen = HashSet::new();
        for (i, change) in x.transformations.iter().enumerate() {
            let path = format!("UpdateRel.transformations[{i}]");
            let column = change.column_target;
            let target = cols
                .get(column as usize)
                .ok_or_else(|| format!("{path}: invalid column_target {column}"))?;
            if !seen.insert(column) {
                return Err(format!("{path}: duplicate column_target {column}"));
            }
            let expression = change
                .transformation
                .as_ref()
                .ok_or_else(|| format!("{path}: missing transformation"))?;
            self.eval(expression, &cols, &x.common)
                .and_then(|value| assignment(&value.ty, &target.ty))
                .map_err(|e| format!("{path}: {e}"))?;
        }
        // UpdateRel returns the number of affected rows.
        Ok(Query::schema(vec![Type {
            kind: Some(ty::Kind::I64(ty::I64 {
                nullability: REQUIRED,
                ..Default::default()
            })),
        }]))
    }

    pub(super) fn ddl(&mut self, x: &DdlRel) -> Result<Query> {
        match x.write_type.as_ref().ok_or("missing DdlRel.write_type")? {
            ddl_rel::WriteType::NamedObject(t) => named_target(&t.names)?,
            ddl_rel::WriteType::ExtensionObject(t) => self.extension_target(t)?,
        }
        if x.object() == DdlObject::Unspecified {
            return Err("missing DdlRel.object".into());
        }
        match x.op() {
            DdlOp::Unspecified => return Err("missing DdlRel.op".into()),
            DdlOp::Drop | DdlOp::DropIfExist => {
                if x.view_definition.is_some()
                    || x.table_schema.is_some()
                    || x.table_defaults.is_some()
                {
                    return Err(
                        "DROP cannot have a view_definition, table_schema or table_defaults".into(),
                    );
                }
                return Ok(Query::statement());
            }
            DdlOp::Create | DdlOp::CreateOrReplace | DdlOp::Alter => (),
        }
        let types = self.mutation_schema("DdlRel", x.table_schema.as_ref())?;
        let defaults = x
            .table_defaults
            .as_ref()
            .ok_or("missing DdlRel.table_defaults")?;
        if defaults.fields.len() != types.len() {
            return Err("DdlRel.table_defaults width does not match table_schema".into());
        }
        for (i, (literal, target)) in defaults.fields.iter().zip(&types).enumerate() {
            self.functions
                .literal(literal)
                .and_then(|value| assignment(&value.ty, target))
                .map_err(|e| format!("DdlRel.table_defaults[{i}]: {e}"))?;
        }
        if x.object() == DdlObject::View {
            let body = self
                .rel(x.view_definition.as_deref())
                .map_err(|e| format!("DdlRel.view_definition: {e}"))?;
            check_input("DdlRel.view_definition", &body.types, &types)?;
        } else if x.view_definition.is_some() {
            return Err("DdlRel.view_definition requires a view".into());
        }
        Ok(Query::statement())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use expression::{field_reference, literal::LiteralType, reference_segment};
    use prost::Message;

    fn check(rel: R, names: &[&str]) -> Result<bool> {
        let plan = Plan {
            version: Some(Version {
                minor_number: 110,
                ..Default::default()
            }),
            execution_behavior: Some(ExecutionBehavior {
                variable_eval_mode: 1,
            }),
            relations: vec![PlanRel {
                rel_type: Some(plan_rel::RelType::Root(RelRoot {
                    input: Some(Rel {
                        rel_type: Some(rel),
                    }),
                    names: names.iter().map(|s| s.to_string()).collect(),
                })),
                ..Default::default()
            }],
            ..Default::default()
        };
        let valid = crate::substrait::plan::validate(&plan.encode_to_vec(), 0, |_| Ok(()))?;
        assert!(valid
            .requirements()
            .iter()
            .any(|r| matches!(r.need, Need::Mutation(_))));
        assert!(valid.authorize(&["db.dst".into()], None).is_err());
        Ok(valid.has_opaque_extensions())
    }

    fn schema() -> NamedStruct {
        NamedStruct {
            names: vec!["active".into(), "id".into()],
            r#struct: Some(ty::Struct {
                types: vec![
                    subquery::bool_type(true),
                    Type {
                        kind: Some(ty::Kind::I64(ty::I64 {
                            nullability: REQUIRED,
                            ..Default::default()
                        })),
                    },
                ],
                nullability: REQUIRED,
                ..Default::default()
            }),
        }
    }

    fn input() -> Box<Rel> {
        Box::new(Rel {
            rel_type: Some(R::Read(Box::new(ReadRel {
                base_schema: Some(schema()),
                read_type: Some(read_rel::ReadType::VirtualTable(Default::default())),
                ..Default::default()
            }))),
        })
    }

    fn target() -> NamedObjectWrite {
        NamedObjectWrite {
            names: vec!["db".into(), "dst".into()],
            ..Default::default()
        }
    }

    fn extension() -> ExtensionObject {
        ExtensionObject {
            detail: Some(prost_types::Any {
                type_url: "type.googleapis.com/example.Target".into(),
                value: vec![],
            }),
        }
    }

    fn write(op: WriteOp) -> WriteRel {
        WriteRel {
            write_type: Some(write_rel::WriteType::NamedTable(target())),
            op: op as i32,
            output: OutputMode::ModifiedRecords as i32,
            input: Some(input()),
            table_schema: Some(schema()),
            ..Default::default()
        }
    }

    #[test]
    fn write_modes_check_ctas_settings_and_propagate_the_input() {
        let records = |w| check(R::Write(Box::new(w)), &["active", "id"]);
        for op in [WriteOp::Insert, WriteOp::Delete, WriteOp::Update] {
            let mut w = write(op);
            assert!(!records(w.clone()).unwrap());
            w.table_schema = None;
            records(w.clone()).unwrap();
            w.create_mode = CreateMode::AppendIfExists as i32;
            assert!(records(w).is_err());
        }
        let mut w = write(WriteOp::Ctas);
        w.write_type = Some(write_rel::WriteType::ExtensionTable(extension()));
        assert!(records(w.clone()).unwrap_err().contains("create_mode"));
        for mode in [
            CreateMode::AppendIfExists,
            CreateMode::ReplaceIfExists,
            CreateMode::IgnoreIfExists,
            CreateMode::ErrorIfExists,
        ] {
            w.create_mode = mode as i32;
            assert!(records(w.clone()).unwrap());
        }
        w.output = OutputMode::NoOutput as i32;
        check(R::Write(Box::new(w.clone())), &[]).unwrap();
        assert!(records(w.clone()).is_err());
        w.table_schema = None;
        assert!(check(R::Write(Box::new(w)), &[])
            .unwrap_err()
            .contains("table_schema"));
    }

    #[test]
    fn emit_addresses_only_the_columns_exposed_by_the_output_mode() {
        let mut w = write(WriteOp::Insert);
        w.common = Some(RelCommon {
            emit_kind: Some(rel_common::EmitKind::Emit(rel_common::Emit {
                output_mapping: vec![1],
            })),
            ..Default::default()
        });
        check(R::Write(Box::new(w.clone())), &["id"]).unwrap();
        w.output = OutputMode::NoOutput as i32;
        assert!(check(R::Write(Box::new(w)), &[])
            .unwrap_err()
            .contains("emit"));
    }

    #[test]
    fn delete_checks_types_nullability_width_and_target_even_without_output() {
        let invalid = |w| check(R::Write(Box::new(w)), &[]).unwrap_err();
        let mut w = write(WriteOp::Delete);
        w.output = OutputMode::NoOutput as i32;
        for ty in [
            subquery::bool_type(false),
            schema().r#struct.unwrap().types.remove(1),
        ] {
            let mut s = schema();
            s.r#struct.as_mut().unwrap().types[0] = ty;
            assert!(invalid(WriteRel {
                table_schema: Some(s),
                ..w.clone()
            })
            .contains("input"));
        }
        let mut s = schema();
        s.names.pop();
        s.r#struct.as_mut().unwrap().types.pop();
        assert!(invalid(WriteRel {
            table_schema: Some(s),
            ..w.clone()
        })
        .contains("input"));
        invalid(WriteRel {
            input: None,
            ..w.clone()
        });
        invalid(WriteRel {
            output: 0,
            ..w.clone()
        });
        invalid(WriteRel { op: 0, ..w.clone() });
        invalid(WriteRel {
            write_type: None,
            ..w.clone()
        });
        w.write_type = Some(write_rel::WriteType::ExtensionTable(Default::default()));
        invalid(w);
    }

    fn field(field: i32) -> Expression {
        let segment = reference_segment::ReferenceType::StructField(Box::new(
            reference_segment::StructField { field, child: None },
        ));
        Expression {
            rex_type: Some(RexType::Selection(Box::new(expression::FieldReference {
                root_type: Some(field_reference::RootType::RootReference(Default::default())),
                reference_type: Some(field_reference::ReferenceType::DirectReference(
                    expression::ReferenceSegment {
                        reference_type: Some(segment),
                    },
                )),
            }))),
        }
    }

    #[test]
    fn update_resolves_expressions_against_the_table_and_returns_a_count() {
        let mut u = UpdateRel {
            update_type: Some(update_rel::UpdateType::NamedTable(NamedTable {
                names: target().names,
                ..Default::default()
            })),
            table_schema: Some(schema()),
            condition: Some(Box::new(field(0))),
            transformations: vec![update_rel::TransformExpression {
                transformation: Some(field(1)),
                column_target: 1,
            }],
            ..Default::default()
        };
        let count = |u| check(R::Update(Box::new(u)), &["modified"]);
        count(u.clone()).unwrap();
        assert!(check(R::Update(Box::new(u.clone())), &[]).is_err());
        for condition in [None, Some(Box::new(field(1))), Some(Box::new(field(2)))] {
            assert!(count(UpdateRel {
                condition,
                ..u.clone()
            })
            .unwrap_err()
            .contains("condition"));
        }
        let mut duplicate = u.clone();
        duplicate.transformations.extend_from_within(..);
        assert!(count(duplicate).unwrap_err().contains("duplicate"));
        for column in [-1, 0, 2] {
            u.transformations[0].column_target = column;
            assert!(count(u.clone()).unwrap_err().contains("transformations[0]"));
        }
        u.transformations[0].column_target = 1;
        u.transformations[0].transformation = Some(Expression {
            rex_type: Some(RexType::Literal(expression::Literal {
                literal_type: Some(LiteralType::I64(7)),
                nullable: true,
                ..Default::default()
            })),
        });
        assert!(count(u.clone()).unwrap_err().contains("nullable"));
        u.transformations[0].transformation = None;
        assert!(count(u.clone()).is_err());
        u.transformations.clear();
        assert!(count(u).is_err());
    }

    fn ddl(object: DdlObject, op: DdlOp) -> DdlRel {
        DdlRel {
            write_type: Some(ddl_rel::WriteType::NamedObject(target())),
            object: object as i32,
            op: op as i32,
            ..Default::default()
        }
    }

    #[test]
    fn ddl_defaults_and_view_body_describe_the_complete_new_row() {
        let result = |d| check(R::Ddl(Box::new(d)), &[]);
        let mut d = ddl(DdlObject::Table, DdlOp::Create);
        assert!(result(d.clone()).unwrap_err().contains("table_schema"));
        d.table_schema = Some(schema());
        assert!(result(d.clone()).unwrap_err().contains("table_defaults"));
        let literal = |value| expression::Literal {
            literal_type: Some(value),
            ..Default::default()
        };
        d.table_defaults = Some(expression::literal::Struct {
            fields: vec![
                literal(LiteralType::Boolean(false)),
                literal(LiteralType::I64(0)),
            ],
        });
        for op in [DdlOp::Create, DdlOp::CreateOrReplace, DdlOp::Alter] {
            d.op = op as i32;
            result(d.clone()).unwrap();
            let mut view = d.clone();
            view.object = DdlObject::View as i32;
            assert!(result(view.clone())
                .unwrap_err()
                .contains("view_definition"));
            view.view_definition = Some(input());
            result(view.clone()).unwrap();
            view.table_schema
                .as_mut()
                .unwrap()
                .r#struct
                .as_mut()
                .unwrap()
                .types[0] = subquery::bool_type(false);
            assert!(result(view.clone())
                .unwrap_err()
                .contains("view_definition column 0"));
            view.view_definition = Some(Box::default());
            assert!(result(view).unwrap_err().contains("view_definition"));
        }
        assert!(result(DdlRel {
            view_definition: Some(input()),
            ..d.clone()
        })
        .is_err());
        d.table_defaults.as_mut().unwrap().fields[1].nullable = true;
        assert!(result(d.clone()).unwrap_err().contains("table_defaults[1]"));
        d.table_defaults.as_mut().unwrap().fields.pop();
        assert!(result(d).unwrap_err().contains("table_defaults"));
    }

    #[test]
    fn drops_require_valid_targets_and_no_view_body() {
        let result = |d| check(R::Ddl(Box::new(d)), &[]);
        let mut d = ddl(DdlObject::View, DdlOp::Drop);
        assert!(!result(d.clone()).unwrap());
        for names in [vec![], vec!["".into()], vec!["db".into(), "nul\0".into()]] {
            d.write_type = Some(ddl_rel::WriteType::NamedObject(NamedObjectWrite {
                names,
                ..Default::default()
            }));
            assert!(result(d.clone()).is_err());
        }
        d.op = DdlOp::DropIfExist as i32;
        d.write_type = Some(ddl_rel::WriteType::ExtensionObject(extension()));
        assert!(result(d.clone()).unwrap());
        assert!(result(DdlRel {
            object: 0,
            ..d.clone()
        })
        .is_err());
        assert!(result(DdlRel { op: 0, ..d.clone() }).is_err());
        d.view_definition = Some(input());
        assert!(result(d).is_err());
    }
}
