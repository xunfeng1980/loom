#![cfg(all(feature = "frontend", feature = "jit"))]

use anyhow::Result;
mod support;
use loom_jit::{Cell, Limits, Query};
use support::compile;

#[test]
fn preflight_neither_warms_llvm_nor_authorizes_a_pinned_input() -> Result<()> {
    let data = 7i32.to_le_bytes();
    let other = 8i32.to_le_bytes();
    let template = compile("SELECT value + 123 FROM input_i32le", Some(&data))?;
    let checked = loom_substrait_scan::validate_plan(&template.to_substrait(), 0)
        .map_err(anyhow::Error::msg)?;
    let checked = std::sync::Arc::new(checked);
    let q = Query::from_checked(checked.clone(), None, None);
    let kernel = q.prepare_jit()?.expect("supported pinned input");
    let limits = Limits::default();
    let bind =
        |input| Query::from_checked(checked.clone(), None, Some(input)).with_kernel(Some(&kernel));
    let q = bind(&other);
    assert_eq!(
        q.run(&limits).unwrap_err().to_string(),
        "DecodeScan input digest mismatch"
    );
    let q = bind(&data);
    let run = q.run(&limits)?;
    assert_eq!(run.cache_hit, Some(false));
    assert_eq!(run.rows, [[Cell::Int(130)]]);
    assert_eq!(q.run(&limits)?.cache_hit, Some(true));
    Ok(())
}
