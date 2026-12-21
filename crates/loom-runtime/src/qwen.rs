//! Closed text-only Qwen3.5-0.8B projection profile. The plan chooses a
//! checked block sequence, never code, resource paths, or loop bounds.
use crate::{
    builder::{self, field, PlanBuilder},
    proto::{
        expression::literal::LiteralType as L,
        r#type::{self as ty, Kind, Nullability},
        Type,
    },
    Error, HostPolicy, Result, RunLimits, ScalarProgram, TensorOp, TensorProgram,
};
use prost::Message;
use std::collections::BTreeMap;

mod block;
use block::{Cache, Layer};

const WIDTH: usize = 1024;
const VOCAB: usize = 248320;
const LAYERS: usize = 24;
const OPS: [TensorOp; 7] = [
    TensorOp::MatVec,
    TensorOp::Rms,
    TensorOp::SwiGlu,
    TensorOp::Conv,
    TensorOp::Delta,
    TensorOp::Rope,
    TensorOp::Attention,
];

fn full_attention(layer: usize) -> bool {
    layer % 4 == 3
}

fn fp() -> Type {
    Type {
        kind: Some(Kind::Fp64(ty::Fp64 {
            nullability: Nullability::Required as i32,
            ..Default::default()
        })),
    }
}

fn residual() -> Vec<u8> {
    let mut b = PlanBuilder::new();
    let input = builder::values(
        builder::schema(vec!["x".into(), "y".into()], vec![fp(); 2]),
        vec![vec![builder::literal(L::Fp64(0.)); 2]],
    );
    let sum = b.function(
        "arithmetic",
        "add:fp64_fp64",
        vec![field(0), field(1)],
        fp(),
    );
    b.root(
        builder::project(input, vec![sum]).expect("two scalar inputs"),
        vec!["out".into()],
    )
    .encode_to_vec()
}

pub struct QwenProgram {
    kernels: Vec<TensorProgram>,
    add: ScalarProgram,
    policy: HostPolicy,
}

impl QwenProgram {
    /// One token step. The frame carries the hidden vector, position and
    /// persistent per-layer histories. Weights are bound by the host.
    pub fn encode() -> Vec<u8> {
        let required = Nullability::Required as i32;
        let weights = Type {
            kind: Some(Kind::Binary(ty::Binary {
                nullability: required,
                ..Default::default()
            })),
        };
        let frame = Type {
            kind: Some(Kind::List(Box::new(ty::List {
                nullability: required,
                r#type: Some(Box::new(fp())),
                ..Default::default()
            }))),
        };
        let mut rel = builder::named(
            vec!["qwen35_08b".into()],
            builder::schema(
                vec!["weights".into(), "frame".into()],
                vec![weights, frame.clone()],
            ),
        );
        let mut b = PlanBuilder::new();
        let embed = b.function(
            "tensor",
            "embed:bin_list",
            vec![field(0), field(1)],
            frame.clone(),
        );
        rel = builder::project(rel, vec![field(0), embed]).expect("fixed embedding");
        for i in 0..LAYERS {
            let signature = if full_attention(i) {
                "full_attention:bin_list_i64"
            } else {
                "delta_attention:bin_list_i64"
            };
            let layer = builder::literal(L::I64(i as i64));
            let att = b.function(
                "tensor",
                signature,
                vec![field(0), field(1), layer.clone()],
                frame.clone(),
            );
            let mlp = b.function(
                "tensor",
                "feed_forward:bin_list_i64",
                vec![field(0), att, layer],
                frame.clone(),
            );
            rel = builder::project(rel, vec![field(0), mlp]).expect("fixed block");
        }
        let head = b.function(
            "tensor",
            "tied_greedy:bin_list",
            vec![field(0), field(1)],
            frame,
        );
        let mut plan = b.root(
            builder::project(rel, vec![head]).expect("fixed logits"),
            vec!["next_frame".into()],
        );
        plan.extension_urns[0].urn = "extension:loom:functions_qwen35_08b_v1".into();
        plan.encode_to_vec()
    }

    /// Only the exact graph is supported. A changed block, argument, column,
    /// extension declaration or unknown field fails before binding any data.
    pub fn load_authorized(bytes: &[u8], policy: &HostPolicy) -> Result<Self> {
        if bytes != Self::encode() {
            return Err(Error::validate(
                "invalid_qwen_plan",
                "expected the canonical Qwen3.5-0.8B text graph",
            ));
        }
        let requirements = crate::Requirements {
            reads: vec![crate::ReadRequirement {
                kind: "named",
                table: vec!["qwen35_08b".into()],
                columns: vec!["weights".into(), "frame".into()],
            }],
            ..Default::default()
        };
        policy
            .authorize_requirements(
                &requirements,
                &crate::Fallibility {
                    risks: [crate::Risk::NonFiniteFloat].into(),
                    outputs: vec![crate::Output {
                        name: "next_frame".into(),
                        nullable: false,
                    }],
                    on_error: crate::ErrorPolicy::Abort,
                },
            )
            .map_err(|e| Error::validate("policy_denied", e.to_string()))?;
        let kernels = OPS
            .iter()
            .map(|&op| TensorProgram::load_authorized(&TensorProgram::encode(op), policy))
            .collect::<Result<_>>()?;
        Ok(Self {
            kernels,
            add: ScalarProgram::load_authorized(&residual(), policy)?,
            policy: policy.clone(),
        })
    }

    /// The host supplies the text tensors by logical name. All matrices are
    /// BF16, only the delta A_log and gated norm vectors use F32.
    pub fn generate(
        &self,
        weights: &BTreeMap<String, &[u8]>,
        prompt: &[usize],
        count: usize,
        limits: RunLimits,
    ) -> Result<Vec<(usize, f64)>> {
        if prompt.is_empty()
            || prompt.iter().any(|&i| i >= VOCAB)
            || count == 0
            || count > 64
            || prompt.len() > 64 - count
        {
            return Err(Error::bind(
                "token_budget",
                "expected a prompt and 1..64 new tokens, at most 64 tokens total",
            ));
        }
        let mut run = Run {
            p: self,
            left: limits,
        };
        let emb = matrix(weights, "embed_tokens.weight", VOCAB, WIDTH)?;
        let norm = vector(weights, "norm.weight", WIDTH, false)?;
        let mut caches: Vec<_> = (0..LAYERS).map(|_| Cache::default()).collect();
        let mut result = Vec::new();
        let mut token = prompt[0];
        for pos in 0..prompt.len() + count - 1 {
            let mut x = unpack(&emb[token * WIDTH * 2..(token + 1) * WIDTH * 2]);
            for (i, cache) in caches.iter_mut().enumerate() {
                let layer = Layer {
                    weights,
                    prefix: format!("layers.{i}."),
                };
                x = layer.step(&mut run, cache, x, pos, full_attention(i))?;
            }
            if let Some(next) = prompt.get(pos + 1) {
                token = *next;
                continue;
            }
            let final_x = run.op(TensorOp::Rms, &x, &norm)?;
            let logits = run.mv(emb, &final_x)?;
            let mut best = 0;
            for i in 1..logits.len() {
                if logits[i] > logits[best] {
                    best = i;
                }
            }
            token = best;
            result.push((token, logits[token]));
            if matches!(token, 248044 | 248046) {
                break;
            }
        }
        Ok(result)
    }
}

struct Run<'a> {
    p: &'a QwenProgram,
    left: RunLimits,
}
impl Run<'_> {
    fn op(&mut self, op: TensorOp, a: &[f64], b: &[f64]) -> Result<Vec<f64>> {
        let i = OPS
            .iter()
            .position(|v| *v == op)
            .expect("registered tensor");
        let (_, n, _) = op
            .shape(a.len(), b.len())
            .ok_or_else(|| Error::bind("tensor_shape", op.name()))?;
        let mut out = vec![0.; n];
        self.p.kernels[i].run_metered(a, b, &mut out, &mut self.left, &self.p.policy)?;
        Ok(out)
    }

    fn mv(&mut self, bytes: &[u8], x: &[f64]) -> Result<Vec<f64>> {
        let mut result = Vec::with_capacity(bytes.len() / (2 * x.len()));
        for tile in bytes.chunks(32 * 2 * x.len()) {
            result.extend(self.op(TensorOp::MatVec, &unpack(tile), x)?);
        }
        Ok(result)
    }

    fn add(&mut self, x: &[f64], y: &[f64]) -> Result<Vec<f64>> {
        let n = x.len();
        let mut input = Vec::with_capacity(2 * n);
        for (a, b) in x.iter().zip(y) {
            input.extend([a.to_bits() as i64, b.to_bits() as i64]);
        }
        let mut output = vec![0; n];
        self.p
            .add
            .run_metered(&input, &mut output, &mut self.left, &self.p.policy)?;
        Ok(output
            .into_iter()
            .map(|v| f64::from_bits(v as u64))
            .collect())
    }
}

fn unpack(b: &[u8]) -> Vec<f64> {
    b.chunks_exact(2)
        .map(|p| f32::from_le_bytes([0, 0, p[0], p[1]]) as f64)
        .collect()
}

fn matrix<'a>(
    w: &BTreeMap<String, &'a [u8]>,
    name: &str,
    rows: usize,
    cols: usize,
) -> Result<&'a [u8]> {
    w.get(name)
        .copied()
        .filter(|b| b.len() == rows * cols * 2)
        .ok_or_else(|| Error::bind("weight_shape", format!("missing or invalid {name}")))
}

fn vector(w: &BTreeMap<String, &[u8]>, name: &str, n: usize, f32_data: bool) -> Result<Vec<f64>> {
    if f32_data {
        Ok(matrix(w, name, n, 2)?
            .chunks_exact(4)
            .map(|p| f32::from_le_bytes(p.try_into().unwrap()) as f64)
            .collect())
    } else {
        Ok(unpack(matrix(w, name, n, 1)?))
    }
}
