//! Data-dependent failures of an already verified portable program.
//! Grants, host budgets and backend support are separate preconditions.
use super::{Capability, Decoder, PolicyDenial, Program};
use crate::Cell;
use anyhow::{ensure, Result};
use loom_substrait_scan::program::Op;
use serde::Serialize;
use std::collections::BTreeSet;

/// A risk describes an operation that can fail for some operands. The
/// analysis includes conditional branches and does not prove value ranges.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Risk {
    /// A byte buffer must satisfy the decoder's length and row contract.
    InvalidInput,
    /// A checked decoder operation can overflow its integer representation.
    DecoderOverflow,
    /// Checked scalar i32 or i64 arithmetic.
    IntegerOverflow,
    /// A scalar DOUBLE operation may produce a non-finite result.
    NonFiniteFloat,
    /// Integer SUM accumulates in a checked i64.
    AggregateOverflow,
    /// DOUBLE SUM and AVG require finite intermediate sums.
    NonFiniteAggregate,
    /// A new portable function must be classified before strict use.
    UnclassifiedFunction,
}

/// Runtime errors discard the whole result, including any preceding rows.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorPolicy {
    Abort,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Output {
    pub name: String,
    /// SQL NULL is a valid result for this field.
    pub nullable: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Fallibility {
    pub risks: BTreeSet<Risk>,
    pub outputs: Vec<Output>,
    pub on_error: ErrorPolicy,
}

impl Fallibility {
    pub fn is_infallible(&self) -> bool {
        self.risks.is_empty()
    }

    /// Reject possible data errors before binding input or executing a plan.
    pub fn require_infallible(&self) -> Result<()> {
        ensure!(
            self.is_infallible(),
            PolicyDenial::Fallible(self.risks.clone())
        );
        Ok(())
    }
}

impl Program {
    /// Inspect the verified input, referenced functions and resolved output
    /// schema without binding bytes, evaluating expressions or compiling code.
    pub fn fallibility(&self) -> Fallibility {
        let mut risks = BTreeSet::new();
        if let Some(decoder) = &self.decoder {
            risks.insert(Risk::InvalidInput);
            let may_overflow = match decoder {
                Decoder::Fold(d) => d.operations().any(|op| matches!(op, Op::Add | Op::Sub)),
                Decoder::Record(d) => {
                    use loom_substrait_scan::record::{record_field::Kind, RecordOp::*};
                    let fields = || d.layout().prefix.iter().chain(&d.layout().row);
                    if fields().any(|f| {
                        matches!(f.kind(), Kind::F4le | Kind::F4be | Kind::F8le | Kind::F8be)
                    }) {
                        risks.insert(Risk::NonFiniteFloat);
                    }
                    fields().any(|f| matches!(f.kind(), Kind::U8le | Kind::U8be) || f.bits == 64)
                        || d.operations()
                            .any(|op| matches!(op, Add | Sub | Mul | Div | Mod | Shl | Negate))
                }
            };
            if may_overflow {
                risks.insert(Risk::DecoderOverflow);
            }
        }
        for (signature, capability) in &self.requirements().functions {
            if matches!(capability, Capability::Boolean | Capability::Compare) {
                continue;
            }
            let risk = match signature.split_once(':') {
                Some(("add" | "subtract" | "multiply", "i32_i32" | "i64_i64")) => {
                    Risk::IntegerOverflow
                }
                Some(("add" | "subtract" | "multiply", "fp32_fp32" | "fp64_fp64")) => {
                    Risk::NonFiniteFloat
                }
                Some(("sum", "i32" | "i64")) => Risk::AggregateOverflow,
                Some(("sum" | "avg", "fp32" | "fp64")) => Risk::NonFiniteAggregate,
                Some(("count" | "min" | "max", _)) => continue,
                _ => Risk::UnclassifiedFunction,
            };
            risks.insert(risk);
        }
        let checked = &self.query.checked;
        let outputs = checked
            .root()
            .names
            .iter()
            .zip(checked.output_types())
            .map(|(name, ty)| Output {
                name: name.clone(),
                nullable: Cell::Null.matches(ty),
            })
            .collect();
        Fallibility {
            risks,
            outputs,
            on_error: ErrorPolicy::Abort,
        }
    }
}
