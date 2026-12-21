//! Static execution bounds shared with the L2S1 runtime.

/// Optional static upper bounds derived from a validated program.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StaticBounds {
    pub max_steps: Option<usize>,
    pub max_input_bytes: Option<usize>,
    pub max_output_cells: Option<usize>,
    pub max_output_bytes: Option<usize>,
    pub max_scratch_bytes: Option<usize>,
}
