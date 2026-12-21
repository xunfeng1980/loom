use super::{matrix, vector, Result, Run, TensorOp, WIDTH};
use std::collections::{BTreeMap, VecDeque};

// Per layer, per generation. Delta and full attention layers use disjoint
// frame layouts, [key,innovation,log_decay] and [rotated_key,value].
#[derive(Default)]
pub(super) struct Cache {
    conv: VecDeque<Vec<f64>>,
    frames: [Vec<f64>; 16],
}

pub(super) struct Layer<'a> {
    pub weights: &'a BTreeMap<String, &'a [u8]>,
    pub prefix: String,
}

impl Layer<'_> {
    fn vec(&self, name: &str, n: usize) -> Result<Vec<f64>> {
        vector(
            self.weights,
            &format!("{}{name}", self.prefix),
            n,
            matches!(name, "linear_attn.A_log" | "linear_attn.norm.weight"),
        )
    }

    fn project(&self, run: &mut Run, name: &str, n: usize, x: &[f64]) -> Result<Vec<f64>> {
        let w = matrix(
            self.weights,
            &format!("{}{name}.weight", self.prefix),
            n,
            x.len(),
        )?;
        run.mv(w, x)
    }

    pub(super) fn step(
        &self,
        run: &mut Run,
        cache: &mut Cache,
        x: Vec<f64>,
        pos: usize,
        full: bool,
    ) -> Result<Vec<f64>> {
        let y = run.op(
            TensorOp::Rms,
            &x,
            &self.vec("input_layernorm.weight", WIDTH)?,
        )?;
        let att = if full {
            self.attention(run, cache, &y, pos)?
        } else {
            self.delta(run, cache, &y)?
        };
        let mid = run.add(&x, &att)?;
        let y = run.op(
            TensorOp::Rms,
            &mid,
            &self.vec("post_attention_layernorm.weight", WIDTH)?,
        )?;
        let gate = self.project(run, "mlp.gate_proj", 3584, &y)?;
        let up = self.project(run, "mlp.up_proj", 3584, &y)?;
        let hidden = run.op(TensorOp::SwiGlu, &gate, &up)?;
        let down = self.project(run, "mlp.down_proj", WIDTH, &hidden)?;
        run.add(&mid, &down)
    }

    fn delta(&self, run: &mut Run, cache: &mut Cache, x: &[f64]) -> Result<Vec<f64>> {
        let a = self.project(run, "linear_attn.in_proj_a", 16, x)?;
        let b = self.project(run, "linear_attn.in_proj_b", 16, x)?;
        let z = self.project(run, "linear_attn.in_proj_z", 2048, x)?;
        let dt = self.vec("linear_attn.dt_bias", 16)?;
        let log = self.vec("linear_attn.A_log", 16)?;
        let norm = self.vec("linear_attn.norm.weight", 128)?;
        let kernel = self.vec("linear_attn.conv1d.weight", 6144 * 4)?;
        if cache.conv.len() == 4 {
            cache.conv.pop_front();
        }
        cache
            .conv
            .push_back(self.project(run, "linear_attn.in_proj_qkv", 6144, x)?);
        let mut qkv = Vec::with_capacity(6144);
        for (index, coefficients) in kernel.chunks_exact(4).enumerate() {
            let mut samples = [0.; 4];
            for (slot, frame) in samples.iter_mut().zip(&cache.conv) {
                *slot = frame[index];
            }
            let value = run.op(TensorOp::Conv, coefficients, &samples[..cache.conv.len()])?;
            qkv.push(value[0]);
        }
        let mut context = Vec::with_capacity(2048);
        for (h, past) in cache.frames.iter_mut().enumerate() {
            let offset = h * 128;
            let mut input = Vec::with_capacity(644);
            for block in qkv.chunks_exact(2048) {
                input.extend_from_slice(&block[offset..offset + 128]);
            }
            input.extend_from_slice(&z[offset..offset + 128]);
            input.extend_from_slice(&norm);
            input.extend([a[h], b[h], dt[h], log[h]]);
            let result = run.op(
                TensorOp::Delta,
                &input,
                if past.is_empty() { &[0.; 257] } else { past },
            )?;
            past.extend_from_slice(&result[..257]);
            context.extend_from_slice(&result[257..]);
        }
        self.project(run, "linear_attn.out_proj", WIDTH, &context)
    }

    fn attention(
        &self,
        run: &mut Run,
        cache: &mut Cache,
        x: &[f64],
        pos: usize,
    ) -> Result<Vec<f64>> {
        let qg = self.project(run, "self_attn.q_proj", 4096, x)?;
        let keys = self.project(run, "self_attn.k_proj", 512, x)?;
        let values = self.project(run, "self_attn.v_proj", 512, x)?;
        let mut k_norm = self.vec("self_attn.k_norm.weight", 256)?;
        let mut q_norm = self.vec("self_attn.q_norm.weight", 256)?;
        k_norm.push(pos as f64);
        q_norm.push(pos as f64);
        for (h, (key, value)) in keys
            .chunks_exact(256)
            .zip(values.chunks_exact(256))
            .enumerate()
        {
            cache.frames[h].extend(run.op(TensorOp::Rope, key, &k_norm)?);
            cache.frames[h].extend_from_slice(value);
        }
        let mut context = Vec::with_capacity(2048);
        for (h, pair) in qg.chunks_exact(512).enumerate() {
            let mut input = run.op(TensorOp::Rope, &pair[..256], &q_norm)?;
            input.extend_from_slice(&pair[256..]);
            context.extend(run.op(TensorOp::Attention, &input, &cache.frames[h / 4])?);
        }
        self.project(run, "self_attn.o_proj", WIDTH, &context)
    }
}
