use crate::{Error, Program, Result, Stage};
use loom_sql::ScalarKernel;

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
        builder::{self, PlanBuilder},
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
