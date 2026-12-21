//! Specialized L2S1 tensor projections. Only the canonical encoding of a
//! complete two-list projection can be bound to the native list ABI.
use crate::{
    builder::{self, PlanBuilder},
    proto::{
        r#type::{Fp64, Kind, List, Nullability},
        Type,
    },
    *,
};
pub use loom_ir::tensor::TensorOp;
use loom_jit::TensorKernel;
use prost::Message;

pub struct TensorProgram {
    op: TensorOp,
    kernel: TensorKernel,
    requirements: Requirements,
    fallibility: Fallibility,
}

impl TensorProgram {
    pub fn encode(op: TensorOp) -> Vec<u8> {
        let required = Nullability::Required as i32;
        let fp = Type {
            kind: Some(Kind::Fp64(Fp64 {
                nullability: required,
                ..Default::default()
            })),
        };
        let list = Type {
            kind: Some(Kind::List(Box::new(List {
                r#type: Some(Box::new(fp.clone())),
                nullability: required,
                ..Default::default()
            }))),
        };
        let schema = builder::schema(vec!["x".into(), "y".into()], vec![list.clone(); 2]);
        let input = builder::named(vec!["tensor".into()], schema);
        let mut b = PlanBuilder::new();
        let call = b.function(
            "tensor",
            &op.signature(),
            vec![builder::field(0), builder::field(1)],
            if op.scalar() { fp } else { list },
        );
        let mut plan = b.root(
            builder::project(input, vec![call]).expect("fixed projection"),
            vec!["result".into()],
        );
        plan.extension_urns[0].urn = TensorOp::URN.into();
        plan.encode_to_vec()
    }

    pub fn load_authorized(bytes: &[u8], policy: &HostPolicy) -> Result<Self> {
        // Exact equality rejects unknown fields, extra relations, casts, options,
        // changed schemas, argument order and trailing data before lowering.
        let op = TensorOp::ALL
            .into_iter()
            .find(|&op| bytes == Self::encode(op))
            .ok_or_else(|| {
                Error::validate(
                    "invalid_tensor_plan",
                    "expected a canonical L2S1 tensor projection",
                )
            })?;
        let requirements = Requirements {
            functions: [(op.signature(), Capability::Arithmetic)].into(),
            capabilities: [Capability::Arithmetic].into(),
            reads: vec![ReadRequirement {
                kind: "named",
                table: vec!["tensor".into()],
                columns: vec!["x".into(), "y".into()],
            }],
            outputs: vec!["result".into()],
        };
        let fallibility = Fallibility {
            risks: [Risk::NonFiniteFloat].into(),
            outputs: vec![Output {
                name: "result".into(),
                nullable: false,
            }],
            on_error: ErrorPolicy::Abort,
        };
        policy
            .authorize_requirements(&requirements, &fallibility)
            .map_err(|e| Error::validate("policy_denied", e.to_string()))?;
        Ok(Self {
            op,
            kernel: TensorKernel::lower(op),
            requirements,
            fallibility,
        })
    }

    pub fn run_authorized(
        &self,
        a: &[f64],
        b: &[f64],
        out: &mut [f64],
        limits: &RunLimits,
        policy: &HostPolicy,
    ) -> Result<bool> {
        policy
            .authorize_requirements(&self.requirements, &self.fallibility)
            .map_err(|e| Error::validate("policy_denied", e.to_string()))?;
        let (_, n, steps) = self
            .op
            .shape(a.len(), b.len())
            .filter(|&(_, n, _)| n == out.len())
            .ok_or_else(|| Error::bind("tensor_shape", "invalid tensor dimensions"))?;
        limits.check_usage(ExecutionUsage {
            steps,
            input_bytes: 8 * (a.len() + b.len()),
            output_cells: n,
            output_bytes: n * 8,
            scratch_bytes: (n + 128) * 8,
        })?;
        self.kernel
            .run(a, b, out)
            .map_err(|e| Error::new(Stage::Execute, "tensor_execution", e.to_string()))
    }
}
