//! Stateful execution of one canonical L2S1 projection chain.
//! The host defines the state prefix and grants. No host effects run here.
use crate::{Error, ExecutionUsage, HostPolicy, Program, Result, RunLimits, Stage};
use loom_jit::TransitionKernel;

/// Upper bound even for a host which grants an otherwise unlimited run.
pub const MAX_TRANSITION_EVENTS: usize = 65_536;

pub struct TransitionProgram {
    program: Program,
    kernel: TransitionKernel,
    cost: ExecutionUsage,
}

/// A proposal. An action ID never grants authority over its arguments or a
/// resource. Validate targets and payloads at the host before performing I/O.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransitionOutput {
    pub state: Vec<i64>,
    pub action: i64,
    pub args: Vec<i64>,
}

pub struct TransitionSession {
    plan: TransitionProgram,
    state: Vec<i64>,
    remaining: RunLimits,
    usage: ExecutionUsage,
    events_left: usize,
    failed: bool,
}

impl TransitionProgram {
    pub fn load_authorized(plan: &[u8], policy: &HostPolicy) -> Result<Self> {
        let program = Program::load(plan)?;
        program.authorize(policy)?;
        let kernel = TransitionKernel::lower(program.encoded())
            .map_err(|e| Error::validate("invalid_transition_plan", e.to_string()))?;
        // Fixed, small widths are checked by the kernel. Charge every project,
        // all CASE arms and all state words on each iteration, even on cache hits.
        let input_bytes = kernel.arity() * size_of::<i64>();
        let output_bytes = kernel.width() * size_of::<i64>();
        let cost = ExecutionUsage {
            steps: program.scalar_row_steps()?,
            input_bytes,
            output_cells: kernel.width(),
            output_bytes,
            scratch_bytes: kernel.scratch_bytes() + input_bytes + output_bytes,
        };
        Ok(Self {
            program,
            kernel,
            cost,
        })
    }

    pub fn cost_per_event(&self) -> ExecutionUsage {
        self.cost
    }

    /// The initial state width determines the input and output prefix. A step
    /// needs at least one event word and must propose exactly one action ID.
    pub fn start(
        self,
        initial: &[i64],
        limits: RunLimits,
        max_events: usize,
    ) -> Result<TransitionSession> {
        if initial.is_empty()
            || initial.len() >= self.kernel.arity()
            || initial.len() >= self.kernel.width()
        {
            return Err(Error::bind(
                "transition_shape",
                "expected a nonempty state prefix, event and action",
            ));
        }
        if !(1..=MAX_TRANSITION_EVENTS).contains(&max_events) {
            return Err(Error::bind(
                "transition_event_limit",
                "max_events must be 1..=65536",
            ));
        }
        Ok(TransitionSession {
            plan: self,
            state: initial.to_vec(),
            remaining: limits,
            usage: ExecutionUsage::default(),
            events_left: max_events,
            failed: false,
        })
    }
}

impl TransitionSession {
    /// Last committed state, including after a failed batch.
    pub fn state(&self) -> &[i64] {
        &self.state
    }

    pub fn usage(&self) -> ExecutionUsage {
        self.usage
    }

    pub fn step(
        &mut self,
        event: &[i64],
        policy: &HostPolicy,
        allowed_actions: &[i64],
    ) -> Result<TransitionOutput> {
        let mut result = self.fold(&[event], policy, allowed_actions)?;
        Ok(result.remove(0))
    }

    /// Bounded event loop. No intermediate action or state is published on
    /// failure. A failed session cannot resume. Prior successful calls stand.
    pub fn fold(
        &mut self,
        events: &[&[i64]],
        policy: &HostPolicy,
        allowed_actions: &[i64],
    ) -> Result<Vec<TransitionOutput>> {
        self.fold_checked(events, policy, allowed_actions, |_| true)
    }

    /// The optional argument check must be a pure predicate, never an effect
    /// handler. Effects belong to the host only after the entire call succeeds.
    pub fn fold_checked(
        &mut self,
        events: &[&[i64]],
        policy: &HostPolicy,
        allowed_actions: &[i64],
        check: impl Fn(&TransitionOutput) -> bool,
    ) -> Result<Vec<TransitionOutput>> {
        self.execute(events.iter().copied(), policy, allowed_actions, check, None)
    }

    /// Reuse one event until a granted stop action is proposed. Exhaustion
    /// before the stop action aborts the batch, including all staged actions.
    pub fn repeat_until(
        &mut self,
        event: &[i64],
        stop_action: i64,
        policy: &HostPolicy,
        allowed_actions: &[i64],
    ) -> Result<Vec<TransitionOutput>> {
        let events = std::iter::repeat_n(event, self.events_left);
        self.execute(events, policy, allowed_actions, |_| true, Some(stop_action))
    }

    fn execute<'a>(
        &mut self,
        events: impl ExactSizeIterator<Item = &'a [i64]>,
        policy: &HostPolicy,
        allowed_actions: &[i64],
        check: impl Fn(&TransitionOutput) -> bool,
        stop: Option<i64>,
    ) -> Result<Vec<TransitionOutput>> {
        if self.failed {
            return Err(Error::bind(
                "transition_failed",
                "session cannot resume after failure",
            ));
        }
        // Errors (including a panic in the host predicate) leave the session poisoned.
        self.failed = true;
        if events.len() > self.events_left {
            return Err(Error::new(
                Stage::ResourceLimit,
                "event_budget",
                "transition event budget exceeded",
            ));
        }
        let kernel = &self.plan.kernel;
        let prefix = self.state.len();
        let mut input = vec![0; kernel.arity()];
        input[..prefix].copy_from_slice(&self.state);
        let mut output = vec![0; kernel.width()];
        let mut staged = Vec::new();
        for event in events {
            self.plan.program.authorize(policy)?;
            if event.len() != input.len() - prefix {
                return Err(Error::bind("transition_event_width", "wrong event width"));
            }
            self.remaining.charge(self.plan.cost)?;
            self.usage.accumulate(self.plan.cost)?;
            self.events_left -= 1;
            input[prefix..].copy_from_slice(event);
            kernel
                .run(&input, &mut output)
                .map_err(|e| Error::new(Stage::Execute, "transition_execution", e.to_string()))?;
            let proposed = TransitionOutput {
                state: output[..prefix].to_vec(),
                action: output[prefix],
                args: output[prefix + 1..].to_vec(),
            };
            if !allowed_actions.contains(&proposed.action) || !check(&proposed) {
                return Err(Error::bind(
                    "action_denied",
                    "transition action or arguments denied by host",
                ));
            }
            input[..prefix].copy_from_slice(&proposed.state);
            let done = stop == Some(proposed.action);
            staged.push(proposed);
            if done {
                break;
            }
        }
        if stop.is_some() && staged.last().map(|row| row.action) != stop {
            return Err(Error::new(
                Stage::ResourceLimit,
                "event_budget",
                "stop action not reached within the transition event budget",
            ));
        }
        self.state.copy_from_slice(&input[..prefix]);
        self.failed = false;
        Ok(staged)
    }
}
