//! Specialized L2S1 tensor projections. Only the canonical encoding of a
//! complete two-list projection can be bound to the native list ABI.
use crate::{
    builder::{self, PlanBuilder},
    proto::{
        r#type::{Fp32, Fp64, Kind, List, Nullability},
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
            kind: Some(if op.uses_f32() {
                Kind::Fp32(Fp32 {
                    nullability: required,
                    ..Default::default()
                })
            } else {
                Kind::Fp64(Fp64 {
                    nullability: required,
                    ..Default::default()
                })
            }),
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
        let mut remaining = *limits;
        self.run_metered(a, b, out, &mut remaining, policy)
    }

    pub fn run_f32_authorized(
        &self,
        a: &[f32],
        b: &[f32],
        out: &mut [f32],
        limits: &RunLimits,
        policy: &HostPolicy,
    ) -> Result<bool> {
        limits.check_usage(self.usage(a.len(), b.len(), out.len(), true, policy)?)?;
        self.kernel
            .run_f32(a, b, out)
            .map_err(|e| Error::new(Stage::Execute, "tensor_execution", e.to_string()))
    }

    pub(crate) fn run_metered(
        &self,
        a: &[f64],
        b: &[f64],
        out: &mut [f64],
        limits: &mut RunLimits,
        policy: &HostPolicy,
    ) -> Result<bool> {
        let usage = self.usage(a.len(), b.len(), out.len(), false, policy)?;
        limits.charge(usage)?;
        self.kernel
            .run(a, b, out)
            .map_err(|e| Error::new(Stage::Execute, "tensor_execution", e.to_string()))
    }

    fn usage(
        &self,
        a: usize,
        b: usize,
        out: usize,
        fp32: bool,
        policy: &HostPolicy,
    ) -> Result<ExecutionUsage> {
        if self.op.uses_f32() != fp32 {
            return Err(Error::bind("tensor_type", "wrong tensor element type"));
        }
        let width = if fp32 { 4 } else { 8 };
        policy
            .authorize_requirements(&self.requirements, &self.fallibility)
            .map_err(|e| Error::validate("policy_denied", e.to_string()))?;
        let (_, n, steps) = self
            .op
            .shape(a, b)
            .filter(|&(_, n, _)| n == out)
            .ok_or_else(|| Error::bind("tensor_shape", "invalid tensor dimensions"))?;
        Ok(ExecutionUsage {
            steps,
            input_bytes: width * (a + b),
            output_cells: n,
            output_bytes: n * width,
            scratch_bytes: n * width + 128 * 8,
        })
    }
}
