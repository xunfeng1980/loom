//! Host-independent L2S1 C ABI. Arrow C Data and IPC carry batches.
use std::alloc::System;

#[global_allocator]
static GLOBAL: System = System;

pub mod l2s1;
