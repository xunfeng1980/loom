use crate::{Error, Program, Result, Stage};
use loom_sql::{Execution, Limits, ScalarKernel};

pub(crate) fn preflight_fixed_sum(plan: &[u8]) -> std::result::Result<(), String> {
    ScalarKernel::preflight_fixed_sum(plan).map_err(|error| format!("{error:#}"))
}

pub(crate) fn run_fixed_sum(
    plan: &[u8],
    input: &[u8],
    limits: &Limits,
) -> std::result::Result<Execution, String> {
    ScalarKernel::run_fixed_sum(plan, input, limits).map_err(|error| format!("{error:#}"))
}

pub struct ScalarProgram {
    _program: Program,
    kernel: ScalarKernel,
}

impl ScalarProgram {
    pub fn load(plan: &[u8]) -> Result<Self> {
        let program = Program::load(plan)?;
        let kernel = ScalarKernel::lower(program.encoded()).map_err(|error| {
            Error::new(Stage::Validate, "invalid_scalar_plan", error.to_string())
        })?;
        Ok(Self {
            _program: program,
            kernel,
        })
    }

    pub fn run(&self, input: &[i64], output: &mut [i64]) -> Result<bool> {
        self.kernel.run(input, output).map_err(|error| {
            if error.to_string() == "JIT INTEGER overflow" {
                Error::new(Stage::Execute, "bigint_overflow", "JIT BIGINT overflow")
            } else {
                Error::new(Stage::Execute, "scalar_execution", error.to_string())
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        builder::{self, field, PlanBuilder},
        proto::{
            expression::literal::LiteralType,
            r#type::{Nullability, I64},
            Type,
        },
    };
    use prost::Message;

    fn ty() -> Type {
        Type {
            kind: Some(crate::proto::r#type::Kind::I64(I64 {
                nullability: Nullability::Required as i32,
                ..Default::default()
            })),
        }
    }

    fn plan(build: impl FnOnce(&mut PlanBuilder) -> crate::proto::Expression) -> Vec<u8> {
        let mut builder = PlanBuilder::new();
        let expression = build(&mut builder);
        let schema = builder::schema(vec!["input".into()], vec![ty()]);
        let values = builder::values(schema, vec![vec![builder::literal(LiteralType::I64(0))]]);
        builder
            .root(
                builder::project(values, vec![expression]).unwrap(),
                vec!["output".into()],
            )
            .encode_to_vec()
    }

    #[test]
    fn host_values_cover_the_full_bigint_domain_and_share_native_code() {
        let bytes = plan(|builder| {
            builder.function(
                "arithmetic",
                "multiply:i64_i64",
                vec![builder::field(0), builder::literal(LiteralType::I64(2))],
                ty(),
            )
        });
        let program = ScalarProgram::load(&bytes).unwrap();
        let input = [0, 1, -2, i64::MIN / 2];
        let mut output = [0; 4];
        program.run(&input, &mut output).unwrap();
        assert_eq!(output, [0, 2, -4, i64::MIN]);
        assert!(program.run(&input, &mut output).unwrap());

        let error = program.run(&[i64::MAX], &mut [0]).unwrap_err();
        assert_eq!(error.code(), "bigint_overflow");
        assert_eq!(error.stage(), Stage::Execute);
    }

    #[test]
    fn bigint_min_max_do_not_confuse_the_minimum_value_with_null() {
        let bytes = plan(|builder| {
            builder.function(
                "comparison",
                "least:any",
                vec![builder::field(0), builder::literal(LiteralType::I64(0))],
                ty(),
            )
        });
        let program = ScalarProgram::load(&bytes).unwrap();
        let input = [i64::MIN, -1, 1];
        let mut output = [0; 3];
        program.run(&input, &mut output).unwrap();
        assert_eq!(output, [i64::MIN, -1, 0]);
    }

    fn fixed_sum_plan() -> (crate::proto::Plan, crate::record::RecordInput) {
        use crate::record::{record_field, record_input, RecordField, RecordInput};
        let layout = RecordInput {
            row: vec![
                RecordField {
                    name: "price".into(),
                    kind: record_field::Kind::S8le as i32,
                    ..Default::default()
                },
                RecordField {
                    name: "discount".into(),
                    kind: record_field::Kind::S8le as i32,
                    ..Default::default()
                },
                RecordField {
                    name: "day".into(),
                    kind: record_field::Kind::S4le as i32,
                    ..Default::default()
                },
            ],
            repeat: record_input::Repeat::Eos as i32,
            ..Default::default()
        };
        let read = builder::record(&layout).unwrap();
        let boolean = Type {
            kind: Some(crate::proto::r#type::Kind::Bool(
                crate::proto::r#type::Boolean {
                    nullability: Nullability::Required as i32,
                    ..Default::default()
                },
            )),
        };
        let nullable = Type {
            kind: Some(crate::proto::r#type::Kind::I64(I64 {
                nullability: Nullability::Nullable as i32,
                ..Default::default()
            })),
        };
        let mut builder = PlanBuilder::new();
        let lower = builder.function(
            "comparison",
            "gte:any_any",
            vec![field(2), builder::literal(LiteralType::I32(0))],
            boolean.clone(),
        );
        let upper = builder.function(
            "comparison",
            "lt:any_any",
            vec![field(2), builder::literal(LiteralType::I32(10))],
            boolean,
        );
        let filtered = builder::filter(builder::filter(read, lower), upper);
        let product = builder.function(
            "arithmetic",
            "multiply:i64_i64",
            vec![field(0), field(1)],
            ty(),
        );
        let projected = builder::project(filtered, vec![product, field(0)]).unwrap();
        let product_sum =
            builder.measure("arithmetic", "sum:i64", vec![field(0)], nullable.clone());
        let price_sum = builder.measure("arithmetic", "sum:i64", vec![field(1)], nullable);
        let mut aggregated =
            builder::aggregate(projected, vec![], vec![product_sum, price_sum]).unwrap();
        let Some(crate::proto::rel::RelType::Aggregate(aggregate)) = &mut aggregated.rel_type
        else {
            unreachable!()
        };
        let Some(crate::proto::rel_common::EmitKind::Emit(emit)) = aggregate
            .common
            .as_mut()
            .and_then(|common| common.emit_kind.as_mut())
        else {
            unreachable!()
        };
        emit.output_mapping = vec![1, 0];
        let projected = builder::project(aggregated, vec![field(1), field(0), field(1)]).unwrap();
        (
            builder.root(
                projected,
                vec!["revenue".into(), "price_sum".into(), "revenue_again".into()],
            ),
            layout,
        )
    }

    fn fixed_row(price: i64, discount: i64, day: i32) -> Vec<u8> {
        [price.to_le_bytes(), discount.to_le_bytes()]
            .concat()
            .into_iter()
            .chain(day.to_le_bytes())
            .collect()
    }

    #[test]
    fn fixed_bigint_sum_is_checked_and_preserves_output_mapping() {
        use crate::{Backend, Cell, HostCatalog, RunLimits};
        let (plan, _) = fixed_sum_plan();
        let program = Program::load(&plan.encode_to_vec()).unwrap();
        let data = [
            fixed_row(100, 2, 1),
            fixed_row(300, 3, -1),
            fixed_row(500, 5, 2),
        ]
        .concat();
        let catalog = HostCatalog::new().with_input(data);
        assert_eq!(
            program.preflight(&catalog, Backend::Jit).unwrap(),
            Backend::Jit
        );
        let first = program
            .run_with_backend(&catalog, Backend::Jit, &RunLimits::default())
            .unwrap();
        assert_eq!(
            first.rows,
            [[Cell::Int(2700), Cell::Int(600), Cell::Int(2700)]]
        );
        assert_eq!(first.cache_hit, Some(false));
        let second = program
            .run_with_backend(&catalog, Backend::Jit, &RunLimits::default())
            .unwrap();
        assert_eq!(second.rows, first.rows);
        assert_eq!(second.cache_hit, Some(true));

        let empty = HostCatalog::new().with_input([]);
        let execution = program
            .run_with_backend(&empty, Backend::Jit, &RunLimits::default())
            .unwrap();
        assert_eq!(execution.rows, [[Cell::Null, Cell::Null, Cell::Null]]);

        let minimum = HostCatalog::new().with_input(fixed_row(i64::MIN, 1, 0));
        let execution = program
            .run_with_backend(&minimum, Backend::Jit, &RunLimits::default())
            .unwrap();
        assert_eq!(
            execution.rows,
            [[
                Cell::Int(i64::MIN),
                Cell::Int(i64::MIN),
                Cell::Int(i64::MIN)
            ]]
        );
    }

    #[test]
    fn fixed_bigint_sum_never_falls_back_after_preflight() {
        use crate::{Backend, HostCatalog, RunLimits, Stage};
        let (plan, _) = fixed_sum_plan();
        let program = Program::load(&plan.encode_to_vec()).unwrap();
        let catalog =
            HostCatalog::new().with_input([fixed_row(i64::MAX, 1, 0), fixed_row(1, 1, 1)].concat());
        assert_eq!(
            program.preflight(&catalog, Backend::Jit).unwrap(),
            Backend::Jit
        );
        let error = program
            .run_with_backend(&catalog, Backend::Jit, &RunLimits::default())
            .unwrap_err();
        assert_eq!(error.stage(), Stage::Execute);
        assert!(error.to_string().contains("BIGINT overflow"), "{error}");
        let catalog = HostCatalog::new().with_input(fixed_row(i64::MAX, 2, 0));
        assert!(program
            .run_with_backend(&catalog, Backend::Jit, &RunLimits::default())
            .unwrap_err()
            .to_string()
            .contains("BIGINT overflow"));

        let catalog = HostCatalog::new().with_input(fixed_row(100, 2, 1));
        let mut limits = RunLimits::default();
        limits.max_output_cells = 0;
        let error = program
            .run_with_backend(&catalog, Backend::Jit, &limits)
            .unwrap_err();
        assert_eq!(error.stage(), Stage::ResourceLimit);
        assert_eq!(error.code(), "output_cell_budget");
        let mut limits = RunLimits::default();
        limits.max_output_bytes = 0;
        let error = program
            .run_with_backend(&catalog, Backend::Jit, &limits)
            .unwrap_err();
        assert_eq!(error.stage(), Stage::ResourceLimit);
        assert_eq!(error.code(), "output_byte_budget");
        let mut limits = RunLimits::default();
        limits.max_steps = 0;
        assert!(program
            .run_with_backend(&catalog, Backend::Jit, &limits)
            .is_err());
        assert!(program.preflight(&catalog, Backend::Interpreter).is_err());
    }

    #[test]
    fn fixed_sum_rejects_nullable_bigint_expressions_during_preflight() {
        use crate::record::{record_field, record_input, RecordField, RecordInput};
        use crate::{Backend, HostCatalog};
        let layout = RecordInput {
            row: vec![RecordField {
                name: "value".into(),
                kind: record_field::Kind::S8le as i32,
                ..Default::default()
            }],
            repeat: record_input::Repeat::Eos as i32,
            ..Default::default()
        };
        let nullable = Type {
            kind: Some(crate::proto::r#type::Kind::I64(I64 {
                nullability: Nullability::Nullable as i32,
                ..Default::default()
            })),
        };
        let mut builder = PlanBuilder::new();
        let input = builder::cast(field(0), nullable.clone());
        let sum = builder.measure("arithmetic", "sum:i64", vec![input], nullable);
        let plan = builder.root(
            builder::aggregate(builder::record(&layout).unwrap(), vec![], vec![sum]).unwrap(),
            vec!["sum".into()],
        );
        let program = Program::load(&plan.encode_to_vec()).unwrap();
        let catalog = HostCatalog::new().with_input(1_i64.to_le_bytes());
        let error = program.preflight(&catalog, Backend::Jit).unwrap_err();
        assert_eq!(error.code(), "backend_unavailable");
    }

    #[test]
    fn scalar_adapter_requires_one_required_bigint_values_projection() {
        let mut nullable = ty();
        let Some(crate::proto::r#type::Kind::I64(ty)) = nullable.kind.as_mut() else {
            unreachable!()
        };
        ty.nullability = Nullability::Nullable as i32;
        let builder = PlanBuilder::new();
        let schema = builder::schema(vec!["input".into()], vec![nullable]);
        let values = builder::values(schema, vec![vec![builder::literal(LiteralType::I64(0))]]);
        let bytes = builder
            .root(
                builder::project(values, vec![builder::field(0)]).unwrap(),
                vec!["output".into()],
            )
            .encode_to_vec();
        let error = match ScalarProgram::load(&bytes) {
            Err(error) => error,
            Ok(_) => panic!("nullable scalar input was accepted"),
        };
        assert_eq!(error.code(), "invalid_scalar_plan");
    }
}
