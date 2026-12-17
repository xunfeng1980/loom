use crate::case::{
    BudgetCase, Case, DeltaCase, FixedCase, FixedRow, FixedShape, FoldCase, InputMutation,
    LengthCase, Offset, PlanCase, RecordQuery, StreamBudgetCase, StreamCase, StreamFixedCase,
    StreamPlan, StreamQuery, StreamShape, StreamVariableCase, Threshold, ValueRow, ValuesCase,
    ValuesExpr, VariableCase, VariableRow,
};

pub struct Seed<T> {
    pub name: &'static str,
    pub case: T,
}

pub fn buffer() -> Vec<Seed<Case>> {
    vec![
        Seed {
            name: "values_expr",
            case: Case {
                plan: PlanCase::Values(ValuesCase {
                    expr: ValuesExpr::Case,
                    rows: vec![
                        ValueRow {
                            x: Some(-5),
                            b: Some(true),
                        },
                        ValueRow {
                            x: Some(3),
                            b: None,
                        },
                        ValueRow {
                            x: Some(i32::MAX),
                            b: Some(false),
                        },
                        ValueRow {
                            x: None,
                            b: Some(true),
                        },
                    ],
                    scale: 3,
                    threshold: 0,
                }),
                budgets: BudgetCase::default(),
            },
        },
        Seed {
            name: "fixed_widths",
            case: Case {
                plan: PlanCase::Fixed(FixedCase {
                    shape: FixedShape::AllWidths,
                    query: RecordQuery::Scan,
                    rows: vec![all_widths_row()],
                    mutation: InputMutation::None,
                }),
                budgets: BudgetCase::default(),
            },
        },
        Seed {
            name: "variable_bad_lengths",
            case: Case {
                plan: PlanCase::Variable(variable(LengthCase::NegativeOne, InputMutation::None)),
                budgets: BudgetCase::default(),
            },
        },
        Seed {
            name: "budget_boundaries",
            case: Case {
                plan: PlanCase::Variable(variable(LengthCase::Exact, InputMutation::None)),
                budgets: BudgetCase {
                    steps: Threshold::at(80, Offset::MinusOne),
                    cells: Threshold::Default,
                    bytes: Threshold::Default,
                },
            },
        },
        Seed {
            name: "cache_sequence",
            case: Case {
                plan: PlanCase::Values(ValuesCase {
                    expr: ValuesExpr::ShortCircuit,
                    rows: vec![
                        ValueRow {
                            x: Some(i32::MAX),
                            b: Some(false),
                        },
                        ValueRow {
                            x: Some(7),
                            b: Some(true),
                        },
                    ],
                    scale: 1,
                    threshold: 0,
                }),
                budgets: BudgetCase::default(),
            },
        },
        Seed {
            name: "fold_extremes",
            case: Case {
                plan: PlanCase::Fold(FoldCase {
                    values: vec![i32::MIN, 20, 21, i32::MAX],
                    mutation: InputMutation::None,
                }),
                budgets: BudgetCase::default(),
            },
        },
        Seed {
            name: "delta_signed",
            case: Case {
                plan: PlanCase::Delta(DeltaCase {
                    initial: 104,
                    deltas: vec![-2, 3],
                    mutation: InputMutation::None,
                }),
                budgets: BudgetCase::default(),
            },
        },
    ]
}

pub fn stream() -> Vec<Seed<StreamCase>> {
    vec![
        Seed {
            name: "stream_late_error",
            case: StreamCase {
                plan: StreamPlan::Variable(stream_variable(
                    LengthCase::Exact,
                    InputMutation::InvalidValue,
                )),
                query: StreamQuery::CountAvg,
                budgets: StreamBudgetCase::default(),
                shape: StreamShape {
                    chunk_bytes: 3,
                    partitions: vec![1, 0, 2, 7, 1],
                    empty_tail: 1,
                },
            },
        },
        Seed {
            name: "stream_budget_boundaries",
            case: StreamCase {
                plan: StreamPlan::Variable(StreamVariableCase {
                    signed_length: false,
                    rows: vec![
                        VariableRow::new(20, LengthCase::Exact, &[], 0),
                        VariableRow::new(20, LengthCase::Exact, &[], 0),
                        VariableRow::new(20, LengthCase::Exact, &[], 0),
                    ],
                    mutation: InputMutation::None,
                }),
                query: StreamQuery::Extremes,
                budgets: StreamBudgetCase {
                    sql: BudgetCase::default(),
                    record_bytes: Threshold::at(5, Offset::Exact),
                    input_bytes: Threshold::at(15, Offset::Exact),
                },
                shape: StreamShape {
                    chunk_bytes: 1,
                    partitions: vec![4, 1, 0, 8],
                    empty_tail: 2,
                },
            },
        },
        Seed {
            name: "stream_fixed_partitions",
            case: StreamCase {
                plan: StreamPlan::Fixed(StreamFixedCase {
                    rows: vec![
                        FixedRow::sensor(i64::MIN, u32::MAX, -100, 0),
                        FixedRow::sensor(9, 7, 20, 50),
                        FixedRow::sensor(10, 8, 150, 100),
                    ],
                    mutation: InputMutation::None,
                }),
                query: StreamQuery::Extremes,
                budgets: StreamBudgetCase::default(),
                shape: StreamShape {
                    chunk_bytes: 17,
                    partitions: vec![16, 0, 1, 30],
                    empty_tail: 0,
                },
            },
        },
    ]
}

fn variable(length: LengthCase, mutation: InputMutation) -> VariableCase {
    VariableCase {
        query: RecordQuery::GlobalAggregate,
        signed_length: true,
        rows: vec![
            VariableRow::new(19, LengthCase::Exact, &[1, 2, 3, 4], 0),
            VariableRow::new(20, LengthCase::Exact, &[], 0),
            VariableRow::new(31, length, &[9], 45),
        ],
        mutation,
    }
}

fn stream_variable(length: LengthCase, mutation: InputMutation) -> StreamVariableCase {
    let variable = variable(length, mutation);
    StreamVariableCase {
        signed_length: variable.signed_length,
        rows: variable.rows,
        mutation: variable.mutation,
    }
}

fn all_widths_row() -> FixedRow {
    let mut row = FixedRow { bytes: [0; 34] };
    row.bytes[0] = 255;
    row.bytes[1..3].copy_from_slice(&(-32767_i16).to_be_bytes());
    row.bytes[3..7].copy_from_slice(&i32::MIN.to_le_bytes());
    row.bytes[7..11].copy_from_slice(&0x87654321_u32.to_le_bytes());
    row.bytes[11..19].copy_from_slice(&(-1_234_567_891_i64).to_be_bytes());
    row.bytes[19..27].copy_from_slice(&i64::MAX.to_le_bytes());
    row.bytes[27..29].copy_from_slice(&0xfedc_u16.to_le_bytes());
    row.bytes[29..33].copy_from_slice(&(-2_000_000_001_i32).to_be_bytes());
    row.bytes[33] = 128;
    row
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oracle::{run_buffer, run_stream};

    #[test]
    fn deterministic_buffer_seeds_reach_both_backends_and_match() {
        for seed in buffer() {
            run_buffer(&seed.case).unwrap_or_else(|e| panic!("{}: {e:#}", seed.name));
        }
    }

    #[test]
    fn every_values_expression_template_is_jit_supported() {
        let mut values = ValuesCase {
            expr: ValuesExpr::Project,
            rows: vec![
                ValueRow {
                    x: Some(-5),
                    b: Some(true),
                },
                ValueRow {
                    x: Some(3),
                    b: None,
                },
                ValueRow {
                    x: None,
                    b: Some(false),
                },
            ],
            scale: 3,
            threshold: -10,
        };
        for expr in [
            ValuesExpr::Project,
            ValuesExpr::FilterProject,
            ValuesExpr::Case,
            ValuesExpr::ShortCircuit,
            ValuesExpr::GlobalAggregate,
        ] {
            values.expr = expr;
            run_buffer(&Case {
                plan: PlanCase::Values(values.clone()),
                budgets: BudgetCase::default(),
            })
            .unwrap_or_else(|e| panic!("{expr:?}: {e:#}"));
        }
    }

    #[test]
    fn every_record_query_template_is_jit_supported() {
        for query in [
            RecordQuery::Scan,
            RecordQuery::FilterProject,
            RecordQuery::GlobalAggregate,
        ] {
            let mut fixed =
                FixedCase::simple(vec![FixedRow::sensor(1, 2, 20, 50)], InputMutation::None);
            fixed.query = query;
            run_buffer(&Case {
                plan: PlanCase::Fixed(fixed),
                budgets: BudgetCase::default(),
            })
            .unwrap_or_else(|e| panic!("fixed {query:?}: {e:#}"));
            let mut variable = variable(LengthCase::Exact, InputMutation::None);
            variable.query = query;
            run_buffer(&Case {
                plan: PlanCase::Variable(variable),
                budgets: BudgetCase::default(),
            })
            .unwrap_or_else(|e| panic!("variable {query:?}: {e:#}"));
        }
    }

    #[test]
    fn deterministic_stream_seeds_reach_both_backends_and_match() {
        for seed in stream() {
            run_stream(&seed.case).unwrap_or_else(|e| panic!("{}: {e:#}", seed.name));
        }
    }

    #[test]
    fn saved_corpus_matches_the_deterministic_constructors() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("corpus");
        for seed in buffer() {
            let path = root.join("jit_buffer").join(format!("{}.json", seed.name));
            let bytes = std::fs::read(&path).unwrap();
            assert_eq!(
                serde_json::from_slice::<Case>(&bytes).unwrap(),
                seed.case,
                "{}",
                path.display()
            );
        }
        for seed in stream() {
            let path = root.join("jit_stream").join(format!("{}.json", seed.name));
            let bytes = std::fs::read(&path).unwrap();
            assert_eq!(
                serde_json::from_slice::<StreamCase>(&bytes).unwrap(),
                seed.case,
                "{}",
                path.display()
            );
        }
    }

    #[test]
    fn seed_json_round_trips() {
        for seed in buffer() {
            let json = serde_json::to_vec(&seed.case).unwrap();
            assert_eq!(serde_json::from_slice::<Case>(&json).unwrap(), seed.case);
        }
        for seed in stream() {
            let json = serde_json::to_vec(&seed.case).unwrap();
            assert_eq!(
                serde_json::from_slice::<StreamCase>(&json).unwrap(),
                seed.case
            );
        }
    }
}
