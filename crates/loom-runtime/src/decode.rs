//! A pinned DecodeScan uses the same policy analysis as its portable DecodeInput.
use crate::{
    builder::{self, PlanBuilder},
    program, Error, ExecutionUsage, HostPolicy, Program, Result, RunLimits, Stage,
};
use loom_jit::DecodeKernel;
use prost::Message;

pub struct DecodeProgram {
    program: Program,
    kernel: DecodeKernel,
    policy: HostPolicy,
    limits: RunLimits,
    usage: ExecutionUsage,
}

impl DecodeProgram {
    pub fn bind(plan: &[u8], input: &[u8]) -> Result<Self> {
        Self::bind_authorized(plan, input, &RunLimits::default(), &HostPolicy::portable())
    }

    /// Reserve the full scan up front. Window size cannot reduce the required
    /// grant. The JIT still checks the original envelope, length and digest.
    pub fn bind_authorized(
        plan: &[u8],
        input: &[u8],
        limits: &RunLimits,
        policy: &HostPolicy,
    ) -> Result<Self> {
        let scan = program::verify(plan).map_err(|e| Error::validate("invalid_decode_plan", e))?;
        let read = builder::decode(&scan.first, &scan.next)?;
        let portable = PlanBuilder::new().root(read, vec!["value".into()]);
        let program = Program::load(&portable.encode_to_vec())?;
        program.authorize(policy)?;
        if input.len() as u64 != scan.size {
            return Err(Error::bind(
                "decode_input",
                "DecodeScan input length mismatch",
            ));
        }
        // verify bounds rows by program::MAX_ROWS. Each fold row is one
        // runtime step. Count the staged i32 output once per row as scratch.
        let rows = scan.rows as usize;
        let bytes = rows * size_of::<i32>();
        let usage = ExecutionUsage {
            steps: rows,
            input_bytes: input.len(),
            output_cells: rows,
            output_bytes: bytes,
            scratch_bytes: bytes,
        };
        limits.check_usage(usage)?;
        let kernel = DecodeKernel::lower(plan, input)
            .map_err(|e| Error::bind("decode_input", e.to_string()))?;
        Ok(Self {
            program,
            kernel,
            policy: policy.clone(),
            limits: *limits,
            usage,
        })
    }

    pub fn read(&self, row: u64, previous: i32, output: &mut [i32]) -> Result<bool> {
        self.read_authorized(row, previous, output, &self.limits, &self.policy)
    }

    /// Recheck the host's current grants, including on a JIT cache hit.
    pub fn read_authorized(
        &self,
        row: u64,
        previous: i32,
        output: &mut [i32],
        limits: &RunLimits,
        policy: &HostPolicy,
    ) -> Result<bool> {
        self.program.authorize(policy)?;
        limits.check_usage(self.usage)?;
        if output.is_empty()
            || row >= self.kernel.rows()
            || output.len() as u64 > self.kernel.rows() - row
        {
            return Err(Error::bind("invalid_window", "invalid stream window"));
        }
        // Overflow may follow valid stores. Publish only a complete window.
        let mut staged = vec![0; output.len()];
        let hit = self.kernel.read(row, previous, &mut staged).map_err(|e| {
            let code = if e.to_string() == "JIT INTEGER overflow" {
                "integer_overflow"
            } else {
                "decode_execution"
            };
            Error::new(Stage::Execute, code, e.to_string())
        })?;
        output.copy_from_slice(&staged);
        Ok(hit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use program::Op::*;

    fn encode(input: &[u8]) -> Vec<u8> {
        program::encode(input, &[ReadI32Le], &[Previous, ReadI8, Add]).unwrap()
    }

    #[test]
    fn pinned_decode_checks_the_full_scan_before_hashing_and_each_window() {
        let input = [7, 0, 0, 0, 2, 3];
        let bytes = encode(&input);
        let allow = HostPolicy::only(&["decode", "arithmetic"]).unwrap();
        let exact = RunLimits {
            max_steps: 3,
            max_input_bytes: 6,
            max_output_cells: 3,
            max_output_bytes: 12,
            max_scratch_bytes: 12,
        };
        let decode = DecodeProgram::bind_authorized(&bytes, &input, &exact, &allow).unwrap();
        let mut out = [0];
        decode.read(0, 0, &mut out).unwrap();
        assert_eq!(out, [7]);
        let wrong = [0; 6];
        for deny in [
            HostPolicy::only(&["decode"]).unwrap(),
            HostPolicy::only(&["arithmetic"]).unwrap(),
            HostPolicy::portable().reject_fallible(),
            HostPolicy::portable().with_columns(&["value"]).unwrap(),
        ] {
            assert_eq!(
                DecodeProgram::bind_authorized(&bytes, &wrong, &exact, &deny)
                    .err()
                    .unwrap()
                    .code(),
                "policy_denied"
            );
            assert_eq!(
                decode
                    .read_authorized(1, 7, &mut out, &exact, &deny)
                    .unwrap_err()
                    .code(),
                "policy_denied"
            );
        }
        for (limit, code) in [
            (
                RunLimits {
                    max_steps: 2,
                    ..exact
                },
                "step_budget",
            ),
            (
                RunLimits {
                    max_input_bytes: 5,
                    ..exact
                },
                "input_budget",
            ),
            (
                RunLimits {
                    max_output_cells: 2,
                    ..exact
                },
                "output_cell_budget",
            ),
            (
                RunLimits {
                    max_output_bytes: 11,
                    ..exact
                },
                "output_byte_budget",
            ),
            (
                RunLimits {
                    max_scratch_bytes: 11,
                    ..exact
                },
                "scratch_budget",
            ),
        ] {
            let e = DecodeProgram::bind_authorized(&bytes, &wrong, &limit, &allow)
                .err()
                .unwrap();
            assert_eq!(e.stage(), Stage::ResourceLimit);
            assert_eq!(e.code(), code);
            assert_eq!(
                decode
                    .read_authorized(1, 7, &mut out, &limit, &allow)
                    .unwrap_err()
                    .code(),
                code
            );
        }
        assert_eq!(out, [7]);
        assert_eq!(
            DecodeProgram::bind(&bytes, &wrong).err().unwrap().code(),
            "decode_input"
        );
        decode.read(1, 7, &mut out).unwrap();
        assert_eq!(out, [9]);
    }

    #[test]
    fn overflow_does_not_publish_a_partial_decode_window() {
        let input = [255, 255, 255, 127, 1];
        let decode = DecodeProgram::bind(&encode(&input), &input).unwrap();
        let mut out = [-1; 2];
        assert_eq!(
            decode.read(0, 0, &mut out).unwrap_err().code(),
            "integer_overflow"
        );
        assert_eq!(out, [-1; 2]);
    }
}
