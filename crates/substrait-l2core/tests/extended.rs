use prost::Message;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};
#[cfg(feature = "jit")]
use substrait_l2core::proto::FetchRel;
use substrait_l2core::{
    builder::{self, aggregate, field, literal, local_file, sort, values, PlanBuilder},
    proto::{
        expression::literal::LiteralType,
        plan_rel,
        r#type::{self as ty, Nullability},
        read_rel::{
            local_files::file_or_files::{FileFormat, ParquetReadOptions, PathType},
            LocalFiles, ReadType,
        },
        rel::RelType,
        sort_field::SortDirection,
        Plan, ReadRel, Rel, Type,
    },
    Backend, Cell, HostCatalog, HostPolicy, LocalFile, PhysicalInput, Program, RunLimits,
    StreamOptions,
};

fn integer32(nullable: bool) -> Type {
    Type {
        kind: Some(ty::Kind::I32(ty::I32 {
            nullability: nullability(nullable),
            ..Default::default()
        })),
    }
}

fn integer64(nullable: bool) -> Type {
    Type {
        kind: Some(ty::Kind::I64(ty::I64 {
            nullability: nullability(nullable),
            ..Default::default()
        })),
    }
}

#[cfg(feature = "jit")]
fn boolean(nullable: bool) -> Type {
    Type {
        kind: Some(ty::Kind::Bool(ty::Boolean {
            nullability: nullability(nullable),
            ..Default::default()
        })),
    }
}

#[cfg(feature = "jit")]
fn double(nullable: bool) -> Type {
    Type {
        kind: Some(ty::Kind::Fp64(ty::Fp64 {
            nullability: nullability(nullable),
            ..Default::default()
        })),
    }
}

fn nullability(nullable: bool) -> i32 {
    (if nullable {
        Nullability::Nullable
    } else {
        Nullability::Required
    }) as i32
}

fn int(value: i32) -> substrait_l2core::proto::Expression {
    literal(LiteralType::I32(value))
}

fn names(items: &[&str]) -> Vec<String> {
    items.iter().map(|name| (*name).into()).collect()
}

#[cfg(feature = "jit")]
fn fetch(input: Rel, count: i64, offset: i64) -> Rel {
    Rel {
        rel_type: Some(RelType::Fetch(Box::new(FetchRel {
            input: Some(Box::new(input)),
            count_expr: Some(Box::new(literal(LiteralType::I64(count)))),
            offset_expr: Some(Box::new(literal(LiteralType::I64(offset)))),
            ..Default::default()
        }))),
    }
}

fn load(plan: &Plan) -> Program {
    Program::load(&plan.encode_to_vec()).unwrap()
}

fn root_rel_mut(plan: &mut Plan) -> &mut Rel {
    let Some(plan_rel::RelType::Root(root)) = &mut plan.relations[0].rel_type else {
        panic!("missing root")
    };
    root.input.as_mut().unwrap()
}

fn read_mut(rel: &mut Rel) -> &mut ReadRel {
    match &mut rel.rel_type {
        Some(RelType::Read(read)) => read,
        Some(RelType::Aggregate(aggregate)) => read_mut(aggregate.input.as_mut().unwrap()),
        Some(RelType::Sort(sort)) => read_mut(sort.input.as_mut().unwrap()),
        _ => panic!("missing read"),
    }
}

fn grouped_plan() -> Plan {
    let input = values(
        builder::schema(names(&["k", "x"]), vec![integer32(false), integer32(true)]),
        vec![
            vec![int(2), int(20)],
            vec![int(1), builder::null(integer32(true))],
            vec![int(2), int(10)],
            vec![int(1), int(5)],
            vec![int(1), builder::null(integer32(true))],
        ],
    );
    let mut builder = PlanBuilder::new();
    let count = builder.measure("aggregate_generic", "count:", vec![], integer64(false));
    let sum = builder.measure("arithmetic", "sum:i32", vec![field(1)], integer64(true));
    builder.root(
        aggregate(input, vec![field(0)], vec![count, sum]).unwrap(),
        names(&["k", "count", "sum"]),
    )
}

fn global_plan(rows: Vec<Vec<substrait_l2core::proto::Expression>>) -> Plan {
    let input = values(builder::schema(names(&["x"]), vec![integer32(true)]), rows);
    let mut builder = PlanBuilder::new();
    let count = builder.measure("aggregate_generic", "count:", vec![], integer64(false));
    let sum = builder.measure("arithmetic", "sum:i32", vec![field(0)], integer64(true));
    builder.root(
        aggregate(input, vec![], vec![count, sum]).unwrap(),
        names(&["count", "sum"]),
    )
}

#[cfg(feature = "jit")]
fn aggregate_input(rows: &[(i32, bool, Option<i32>)]) -> Rel {
    values(
        builder::schema(
            names(&["k", "flag", "x"]),
            vec![integer32(false), boolean(false), integer32(true)],
        ),
        rows.iter()
            .map(|&(k, flag, x)| {
                vec![
                    int(k),
                    literal(LiteralType::Boolean(flag)),
                    x.map_or_else(|| builder::null(integer32(true)), int),
                ]
            })
            .collect(),
    )
}

#[cfg(feature = "jit")]
fn all_measures(builder: &mut PlanBuilder) -> Vec<substrait_l2core::proto::aggregate_rel::Measure> {
    let count = builder.measure("aggregate_generic", "count:", vec![], integer64(false));
    let count_x = builder.measure(
        "aggregate_generic",
        "count:any",
        vec![field(2)],
        integer64(false),
    );
    let sum = builder.measure("arithmetic", "sum:i32", vec![field(2)], integer64(true));
    let min = builder.measure("arithmetic", "min:i32", vec![field(2)], integer32(true));
    let max = builder.measure("arithmetic", "max:i32", vec![field(2)], integer32(true));
    let avg = builder.measure(
        "arithmetic",
        "avg:fp64",
        vec![builder::cast(field(2), double(true))],
        double(true),
    );
    vec![count, count_x, sum, min, max, avg]
}

#[cfg(feature = "jit")]
fn full_aggregate_plan(rows: &[(i32, bool, Option<i32>)], grouped: bool) -> Plan {
    let input = aggregate_input(rows);
    let mut builder = PlanBuilder::new();
    let measures = all_measures(&mut builder);
    let keys = if grouped {
        vec![field(0), field(1)]
    } else {
        vec![]
    };
    let mut output = if grouped {
        names(&["k", "flag"])
    } else {
        vec![]
    };
    output.extend(names(&["count", "count_x", "sum", "min", "max", "avg"]));
    builder.root(aggregate(input, keys, measures).unwrap(), output)
}

#[cfg(feature = "jit")]
fn canonical_cell(cell: &Cell) -> String {
    match cell {
        Cell::Null => "null".into(),
        Cell::Int(value) => format!("int:{value}"),
        Cell::Bool(value) => format!("bool:{value}"),
        Cell::Double(value) => format!("double:{:016x}", value.get().to_bits()),
        other => panic!("unexpected test value {other:?}"),
    }
}

#[cfg(feature = "jit")]
fn grouped_oracle(rows: &[(i32, bool, Option<i32>)]) -> Vec<Vec<String>> {
    use std::collections::BTreeMap;
    #[derive(Default)]
    struct State {
        first: usize,
        count: i64,
        count_x: i64,
        sum: i64,
        min: Option<i32>,
        max: Option<i32>,
        real_sum: f64,
    }
    let mut groups: BTreeMap<(i32, bool), State> = BTreeMap::new();
    for (first, &(k, flag, x)) in rows.iter().enumerate() {
        let state = groups.entry((k, flag)).or_default();
        if state.count == 0 {
            state.first = first;
        }
        state.count += 1;
        if let Some(x) = x {
            state.count_x += 1;
            state.sum += i64::from(x);
            state.min = Some(state.min.map_or(x, |old| old.min(x)));
            state.max = Some(state.max.map_or(x, |old| old.max(x)));
            state.real_sum += f64::from(x);
        }
    }
    let mut groups = groups.into_iter().collect::<Vec<_>>();
    groups.sort_by_key(|(_, state)| state.first);
    groups
        .into_iter()
        .map(|((k, flag), state)| {
            let mut row = vec![
                format!("int:{k}"),
                format!("bool:{flag}"),
                format!("int:{}", state.count),
                format!("int:{}", state.count_x),
            ];
            row.push(if state.count_x == 0 {
                "null".into()
            } else {
                format!("int:{}", state.sum)
            });
            row.push(state.min.map_or("null".into(), |v| format!("int:{v}")));
            row.push(state.max.map_or("null".into(), |v| format!("int:{v}")));
            row.push(if state.count_x == 0 {
                "null".into()
            } else {
                format!(
                    "double:{:016x}",
                    (state.real_sum / state.count_x as f64).to_bits()
                )
            });
            row
        })
        .collect()
}

#[cfg(feature = "jit")]
fn canonical_rows(rows: &[Vec<Cell>]) -> Vec<Vec<String>> {
    rows.iter()
        .map(|row| row.iter().map(canonical_cell).collect())
        .collect()
}

#[test]
fn grouped_aggregate_loads_and_empty_input_preserves_sql_semantics() {
    let grouped = load(&grouped_plan());
    assert!(grouped
        .requirements()
        .capabilities
        .contains(&substrait_l2core::Capability::Aggregate));
    assert_eq!(grouped.schema().names, ["k", "count", "sum"]);

    let empty = load(&global_plan(vec![]));
    assert_eq!(empty.static_bounds().max_output_cells, Some(2));
    assert_eq!(empty.static_bounds().max_scratch_bytes, None);
    #[cfg(not(feature = "jit"))]
    {
        for program in [&grouped, &empty] {
            assert_eq!(
                program
                    .run(&HostCatalog::new(), &RunLimits::default())
                    .unwrap_err()
                    .code(),
                "backend_unavailable"
            );
        }
    }
    #[cfg(feature = "jit")]
    {
        assert_eq!(
            grouped
                .run(&HostCatalog::new(), &RunLimits::default())
                .unwrap(),
            [
                [Cell::Int(2), Cell::Int(2), Cell::Int(30)],
                [Cell::Int(1), Cell::Int(3), Cell::Int(5)],
            ]
        );
        assert_eq!(
            empty
                .run(&HostCatalog::new(), &RunLimits::default())
                .unwrap(),
            [[Cell::Int(0), Cell::Null]]
        );
        let empty_grouped = load(&full_aggregate_plan(&[], true));
        assert!(empty_grouped
            .run(&HostCatalog::new(), &RunLimits::default())
            .unwrap()
            .is_empty());

        let mut builder = PlanBuilder::new();
        let count = builder.measure("aggregate_generic", "count:", vec![], integer64(false));
        let filtered = builder::filter(
            aggregate_input(&[(1, true, Some(2))]),
            literal(LiteralType::Boolean(false)),
        );
        let no_groups = builder.root(
            aggregate(filtered, vec![field(0)], vec![count]).unwrap(),
            names(&["k", "count"]),
        );
        assert!(load(&no_groups)
            .run(&HostCatalog::new(), &RunLimits::default())
            .unwrap()
            .is_empty());
    }
}

#[test]
fn sort_supports_all_directions_with_stable_null_ordering() {
    let input = || {
        values(
            builder::schema(names(&["k", "id"]), vec![integer32(true), integer32(false)]),
            vec![
                vec![int(2), int(0)],
                vec![builder::null(integer32(true)), int(1)],
                vec![int(1), int(2)],
                vec![int(2), int(3)],
                vec![builder::null(integer32(true)), int(4)],
            ],
        )
    };
    for (direction, expected) in [
        (SortDirection::AscNullsFirst, [1, 4, 2, 0, 3]),
        (SortDirection::AscNullsLast, [2, 0, 3, 1, 4]),
        (SortDirection::DescNullsFirst, [1, 4, 0, 3, 2]),
        (SortDirection::DescNullsLast, [0, 3, 2, 1, 4]),
    ] {
        let plan = PlanBuilder::new().root(
            sort(input(), vec![(field(0), direction)]),
            names(&["k", "id"]),
        );
        let program = load(&plan);
        assert_eq!(program.schema().names, ["k", "id"]);
        assert_eq!(program.static_bounds().max_scratch_bytes, None);
        #[cfg(feature = "jit")]
        {
            let rows = program
                .run(&HostCatalog::new(), &RunLimits::default())
                .unwrap();
            let ids = rows
                .iter()
                .map(|row| match row[1] {
                    Cell::Int(id) => id,
                    _ => panic!("expected id"),
                })
                .collect::<Vec<_>>();
            assert_eq!(ids, expected);
        }
        #[cfg(not(feature = "jit"))]
        {
            let _ = expected;
            assert_eq!(program.static_bounds().max_scratch_bytes, None);
            assert_eq!(
                program
                    .run(&HostCatalog::new(), &RunLimits::default())
                    .unwrap_err()
                    .code(),
                "backend_unavailable"
            );
        }
    }
}

#[cfg(feature = "jit")]
#[test]
fn sort_and_fetch_cover_multiple_keys_groups_and_empty_inputs() {
    let input = values(
        builder::schema(
            names(&["k", "flag", "id"]),
            vec![integer32(true), boolean(false), integer32(false)],
        ),
        vec![
            vec![int(2), literal(LiteralType::Boolean(true)), int(0)],
            vec![
                builder::null(integer32(true)),
                literal(LiteralType::Boolean(false)),
                int(1),
            ],
            vec![int(1), literal(LiteralType::Boolean(true)), int(2)],
            vec![int(2), literal(LiteralType::Boolean(false)), int(3)],
            vec![
                builder::null(integer32(true)),
                literal(LiteralType::Boolean(false)),
                int(4),
            ],
            vec![int(2), literal(LiteralType::Boolean(true)), int(5)],
        ],
    );
    let sorted = sort(
        input,
        vec![
            (field(0), SortDirection::AscNullsLast),
            (field(1), SortDirection::DescNullsFirst),
        ],
    );
    let plan = PlanBuilder::new().root(fetch(sorted, 3, 1), names(&["k", "flag", "id"]));
    assert_eq!(
        load(&plan)
            .run(&HostCatalog::new(), &RunLimits::default())
            .unwrap(),
        [
            [Cell::Int(2), Cell::Bool(true), Cell::Int(0)],
            [Cell::Int(2), Cell::Bool(true), Cell::Int(5)],
            [Cell::Int(2), Cell::Bool(false), Cell::Int(3)],
        ]
    );

    let rows = [
        (2, true, Some(20)),
        (1, false, None),
        (2, true, Some(10)),
        (1, false, Some(5)),
        (2, false, Some(7)),
        (2, true, None),
        (1, false, None),
        (2, false, Some(-3)),
    ];
    let mut grouped_aggregate = full_aggregate_plan(&rows, true);
    let grouped = root_rel_mut(&mut grouped_aggregate).clone();
    let sorted = sort(grouped, vec![(field(7), SortDirection::DescNullsLast)]);
    *root_rel_mut(&mut grouped_aggregate) = fetch(sorted, 1, 1);
    let execution = load(&grouped_aggregate)
        .run(&HostCatalog::new(), &RunLimits::default())
        .unwrap();
    assert_eq!(
        canonical_rows(&execution),
        [[
            "int:1",
            "bool:false",
            "int:3",
            "int:1",
            "int:5",
            "int:5",
            "int:5",
            &format!("double:{:016x}", 5.0f64.to_bits()),
        ]
        .map(str::to_owned)]
    );

    let null_rows = [(4, true, None), (3, false, None), (1, false, Some(1))];
    let mut null_averages = full_aggregate_plan(&null_rows, true);
    let relation = root_rel_mut(&mut null_averages).clone();
    *root_rel_mut(&mut null_averages) =
        sort(relation, vec![(field(7), SortDirection::AscNullsFirst)]);
    let execution = load(&null_averages)
        .run(&HostCatalog::new(), &RunLimits::default())
        .unwrap();
    let keys = execution
        .iter()
        .map(|row| row[0].clone())
        .collect::<Vec<_>>();
    assert_eq!(keys, [Cell::Int(4), Cell::Int(3), Cell::Int(1)]);

    let mut global_plan = full_aggregate_plan(&rows, false);
    let global = root_rel_mut(&mut global_plan).clone();
    *root_rel_mut(&mut global_plan) = fetch(global, 0, 0);
    assert!(load(&global_plan)
        .run(&HostCatalog::new(), &RunLimits::default())
        .unwrap()
        .is_empty());

    let empty = values(
        builder::schema(names(&["x"]), vec![integer32(false)]),
        vec![],
    );
    let plan = PlanBuilder::new().root(
        fetch(
            sort(empty, vec![(field(0), SortDirection::AscNullsFirst)]),
            10,
            2,
        ),
        names(&["x"]),
    );
    assert!(load(&plan)
        .run(&HostCatalog::new(), &RunLimits::default())
        .unwrap()
        .is_empty());

    let plain = values(
        builder::schema(names(&["x"]), vec![integer32(false)]),
        vec![vec![int(3)], vec![int(1)], vec![int(2)]],
    );
    let plan = PlanBuilder::new().root(fetch(plain, 1, 1), names(&["x"]));
    assert_eq!(
        load(&plan)
            .run(&HostCatalog::new(), &RunLimits::default())
            .unwrap(),
        [[Cell::Int(1)]]
    );

    let mut grouped = grouped_plan();
    let relation = root_rel_mut(&mut grouped).clone();
    *root_rel_mut(&mut grouped) = fetch(relation, 1, 1);
    assert_eq!(
        load(&grouped)
            .run(&HostCatalog::new(), &RunLimits::default())
            .unwrap(),
        [[Cell::Int(1), Cell::Int(3), Cell::Int(5)]]
    );
}

#[cfg(feature = "jit")]
#[test]
fn computed_sort_keys_stay_hidden_behind_a_post_projection() {
    let input = values(
        builder::schema(names(&["x"]), vec![integer32(false)]),
        vec![vec![int(2)], vec![int(1)], vec![int(3)]],
    );
    let mut builder = PlanBuilder::new();
    let key = builder.function(
        "arithmetic",
        "add:i32_i32",
        vec![field(0), int(10)],
        integer32(false),
    );
    let helper = builder::project(input, vec![field(0), key]).unwrap();
    let sorted = sort(helper, vec![(field(1), SortDirection::DescNullsLast)]);
    let post = Rel {
        rel_type: Some(RelType::Project(Box::new(
            substrait_l2core::proto::ProjectRel {
                input: Some(Box::new(sorted)),
                expressions: vec![field(0)],
                common: Some(substrait_l2core::proto::RelCommon {
                    emit_kind: Some(substrait_l2core::proto::rel_common::EmitKind::Emit(
                        substrait_l2core::proto::rel_common::Emit {
                            output_mapping: vec![2],
                        },
                    )),
                    ..Default::default()
                }),
                ..Default::default()
            },
        ))),
    };
    let plan = builder.root(fetch(post, 2, 0), names(&["x"]));
    let execution = load(&plan)
        .bind(&HostCatalog::new())
        .unwrap()
        .run_with_backend(Backend::Jit, &RunLimits::default())
        .unwrap();
    assert_eq!(execution.backend, Backend::Jit);
    assert_eq!(execution.rows, vec![vec![Cell::Int(3)], vec![Cell::Int(2)]]);
}

#[test]
fn unsupported_sort_direction_is_rejected_before_execution() {
    let input = values(
        builder::schema(names(&["x"]), vec![integer32(false)]),
        vec![vec![int(1)]],
    );
    let plan = PlanBuilder::new().root(
        sort(input, vec![(field(0), SortDirection::Clustered)]),
        names(&["x"]),
    );
    assert_eq!(
        Program::load(&plan.encode_to_vec()).err().unwrap().code(),
        "profile_rejected"
    );
}

#[cfg(feature = "jit")]
#[test]
fn sort_and_fetch_preserve_budgets_overflow_and_cache_rebinding() {
    let input = || {
        values(
            builder::schema(names(&["x"]), vec![integer32(false)]),
            vec![vec![int(3)], vec![int(1)], vec![int(2)]],
        )
    };
    let plan = PlanBuilder::new().root(
        fetch(
            sort(input(), vec![(field(0), SortDirection::AscNullsLast)]),
            2,
            1,
        ),
        names(&["x"]),
    );
    let program = load(&plan);
    assert_eq!(
        program
            .run(
                &HostCatalog::new(),
                &RunLimits {
                    max_steps: 3,
                    ..RunLimits::default()
                },
            )
            .unwrap_err()
            .code(),
        "step_budget"
    );
    assert!(program
        .run(
            &HostCatalog::new(),
            &RunLimits {
                max_output_bytes: 32,
                ..RunLimits::default()
            },
        )
        .is_err());
    assert!(program
        .run(
            &HostCatalog::new(),
            &RunLimits {
                max_scratch_bytes: 0,
                ..RunLimits::default()
            },
        )
        .unwrap_err()
        .to_string()
        .contains("scratch"));

    let mut builder = PlanBuilder::new();
    let overflow = builder.function(
        "arithmetic",
        "add:i32_i32",
        vec![field(0), int(1)],
        integer32(false),
    );
    let overflowing_input = values(
        builder::schema(names(&["x"]), vec![integer32(false)]),
        vec![vec![int(i32::MAX)]],
    );
    let projected = builder::project(overflowing_input, vec![overflow]).unwrap();
    let plan = builder.root(
        fetch(
            sort(projected, vec![(field(0), SortDirection::AscNullsFirst)]),
            0,
            0,
        ),
        names(&["x"]),
    );
    assert!(load(&plan)
        .run(&HostCatalog::new(), &RunLimits::default())
        .unwrap_err()
        .to_string()
        .contains("INTEGER overflow"));

    let rebound = values(
        builder::schema(names(&["x"]), vec![integer32(false)]),
        vec![vec![int(9)], vec![int(7)], vec![int(8)]],
    );
    let plan = PlanBuilder::new().root(
        sort(rebound, vec![(field(0), SortDirection::AscNullsLast)]),
        names(&["x"]),
    );
    let second = load(&plan);
    let catalog = HostCatalog::new();
    assert_eq!(
        second
            .bind(&catalog)
            .unwrap()
            .run_with_backend(Backend::Jit, &RunLimits::default())
            .unwrap()
            .cache_hit,
        Some(false)
    );
    let original = PlanBuilder::new().root(
        sort(input(), vec![(field(0), SortDirection::AscNullsLast)]),
        names(&["x"]),
    );
    let rebound = load(&original)
        .bind(&catalog)
        .unwrap()
        .run_with_backend(Backend::Jit, &RunLimits::default())
        .unwrap();
    assert_eq!(rebound.cache_hit, Some(true));
    assert_eq!(
        rebound.rows,
        [[Cell::Int(1)], [Cell::Int(2)], [Cell::Int(3)]]
    );
}

fn jit_plan() -> Plan {
    let input = values(
        builder::schema(names(&["x"]), vec![integer32(false)]),
        vec![vec![int(1)], vec![int(2)], vec![int(3)]],
    );
    let mut builder = PlanBuilder::new();
    let sum = builder.measure("arithmetic", "sum:i32", vec![field(0)], integer64(true));
    builder.root(
        aggregate(input, vec![], vec![sum]).unwrap(),
        names(&["sum"]),
    )
}

#[test]
fn bound_program_rejects_interpreter_and_auto_is_jit_only() {
    let program = load(&jit_plan());
    let catalog = HostCatalog::new();
    let bound = program.bind(&catalog).unwrap();
    let error = bound.preflight(Backend::Interpreter).unwrap_err();
    assert_eq!(error.code(), "backend_unavailable");
    let error = bound
        .run_with_backend(Backend::Interpreter, &RunLimits::default())
        .unwrap_err();
    assert_eq!(error.code(), "backend_unavailable");

    #[cfg(not(feature = "jit"))]
    {
        assert_eq!(
            program
                .preflight(&catalog, Backend::Auto)
                .unwrap_err()
                .code(),
            "backend_unavailable"
        );
        assert!(bound.preflight(Backend::Jit).is_err());
        let error = bound.run(&RunLimits::default()).unwrap_err();
        assert_eq!(error.code(), "backend_unavailable");
    }
    #[cfg(feature = "jit")]
    {
        assert_eq!(
            program.preflight(&catalog, Backend::Auto).unwrap(),
            Backend::Jit
        );
        assert_eq!(bound.preflight(Backend::Jit).unwrap(), Backend::Jit);
        let automatic = bound
            .run_with_backend(Backend::Auto, &RunLimits::default())
            .unwrap();
        assert_eq!(automatic.backend, Backend::Jit);
        assert_eq!(automatic.rows, [[Cell::Int(6)]]);
        assert_eq!(bound.run(&RunLimits::default()).unwrap(), automatic.rows);

        let grouped = load(&grouped_plan());
        let bound = grouped.bind(&catalog).unwrap();
        assert_eq!(bound.preflight(Backend::Jit).unwrap(), Backend::Jit);
        assert_eq!(
            bound
                .run_with_backend(Backend::Auto, &RunLimits::default())
                .unwrap()
                .backend,
            Backend::Jit
        );
    }
}

#[cfg(feature = "jit")]
#[test]
fn global_aggregate_regression_covers_all_measure_kinds() {
    let rows = [(7, true, Some(1)), (8, false, None), (9, true, Some(3))];
    let catalog = HostCatalog::new();
    let program = load(&full_aggregate_plan(&rows, false));
    let execution = program
        .bind(&catalog)
        .unwrap()
        .run_with_backend(Backend::Jit, &RunLimits::default())
        .unwrap();
    assert_eq!(execution.backend, Backend::Jit);
    assert_eq!(
        canonical_rows(&execution.rows),
        [[
            "int:3",
            "int:2",
            "int:4",
            "int:1",
            "int:3",
            &format!("double:{:016x}", 2.0f64.to_bits()),
        ]
        .map(str::to_owned)]
    );
    let empty = load(&full_aggregate_plan(&[], false))
        .run(&catalog, &RunLimits::default())
        .unwrap();
    assert_eq!(
        canonical_rows(&empty),
        [["int:0", "int:0", "null", "null", "null", "null"].map(str::to_owned)]
    );
}

#[cfg(feature = "jit")]
#[test]
fn grouped_multi_key_aggregates_match_independent_oracle() {
    let cases = vec![
        vec![
            (2, true, Some(20)),
            (1, false, None),
            (2, true, Some(10)),
            (1, false, Some(5)),
            (2, false, Some(7)),
            (2, true, None),
            (1, false, None),
            (2, false, Some(-3)),
        ],
        vec![(4, true, None), (4, true, None)],
        vec![(-1, false, Some(-8)), (-1, false, Some(2))],
        vec![],
    ];
    let catalog = HostCatalog::new();
    for rows in cases {
        let program = load(&full_aggregate_plan(&rows, true));
        let execution = program
            .bind(&catalog)
            .unwrap()
            .run_with_backend(Backend::Jit, &RunLimits::default())
            .unwrap();
        assert_eq!(execution.backend, Backend::Jit);
        assert_eq!(canonical_rows(&execution.rows), grouped_oracle(&rows));
    }
}

#[cfg(feature = "jit")]
#[test]
fn grouped_aggregate_checks_overflow_and_cumulative_budgets() {
    let mut builder = PlanBuilder::new();
    let key = builder.function(
        "arithmetic",
        "add:i32_i32",
        vec![field(0), int(i32::MAX)],
        integer32(false),
    );
    let count = builder.measure("aggregate_generic", "count:", vec![], integer64(false));
    let overflow = builder.root(
        aggregate(
            aggregate_input(&[(1, true, Some(2))]),
            vec![key],
            vec![count],
        )
        .unwrap(),
        names(&["k", "count"]),
    );
    assert!(load(&overflow)
        .run(&HostCatalog::new(), &RunLimits::default())
        .unwrap_err()
        .to_string()
        .contains("INTEGER overflow"));

    let catalog = HostCatalog::new();
    let program = load(&grouped_plan());
    let bound = program.bind(&catalog).unwrap();
    for limits in [
        RunLimits {
            max_steps: 4,
            ..RunLimits::default()
        },
        RunLimits {
            max_steps: 5,
            ..RunLimits::default()
        },
        RunLimits {
            max_scratch_bytes: 0,
            ..RunLimits::default()
        },
        RunLimits {
            max_output_cells: 3,
            ..RunLimits::default()
        },
        RunLimits {
            max_output_bytes: 120,
            ..RunLimits::default()
        },
    ] {
        assert!(bound.run(&limits).is_err(), "limits {limits:?} must fail");
    }
    assert_eq!(
        bound.run(&RunLimits::default()).unwrap(),
        [
            [Cell::Int(2), Cell::Int(2), Cell::Int(30)],
            [Cell::Int(1), Cell::Int(3), Cell::Int(5)],
        ]
    );
}

#[cfg(feature = "jit")]
#[test]
fn grouped_cache_rebinds_values_without_changing_native_code() {
    let catalog = HostCatalog::new();
    let first = load(&grouped_plan());
    let first_bound = first.bind(&catalog).unwrap();
    let first_execution = first_bound.run(&RunLimits::default()).unwrap();
    assert_eq!(
        first_execution,
        [
            [Cell::Int(2), Cell::Int(2), Cell::Int(30)],
            [Cell::Int(1), Cell::Int(3), Cell::Int(5)],
        ]
    );

    let input = values(
        builder::schema(names(&["k", "x"]), vec![integer32(false), integer32(true)]),
        vec![vec![int(3), int(4)], vec![int(3), int(6)]],
    );
    let mut builder = PlanBuilder::new();
    let count = builder.measure("aggregate_generic", "count:", vec![], integer64(false));
    let sum = builder.measure("arithmetic", "sum:i32", vec![field(1)], integer64(true));
    let second = builder.root(
        aggregate(input, vec![field(0)], vec![count, sum]).unwrap(),
        names(&["k", "count", "sum"]),
    );
    let second = load(&second);
    let rebound = second
        .bind(&catalog)
        .unwrap()
        .run_with_backend(Backend::Jit, &RunLimits::default())
        .unwrap();
    assert_eq!(rebound.cache_hit, Some(true));
    assert_eq!(rebound.rows, [[Cell::Int(3), Cell::Int(2), Cell::Int(10)]]);
    assert_eq!(
        first_bound
            .run_with_backend(Backend::Jit, &RunLimits::default())
            .unwrap()
            .cache_hit,
        Some(true)
    );
}

fn record_layout() -> substrait_l2core::record::RecordInput {
    use substrait_l2core::record::{record_field::Kind, record_input::Repeat, RecordField};
    substrait_l2core::record::RecordInput {
        row: vec![RecordField {
            name: "x".into(),
            kind: Kind::S4le as i32,
            ..Default::default()
        }],
        repeat: Repeat::Eos as i32,
        ..Default::default()
    }
}

fn local_plan(uri: &str) -> Plan {
    let physical = builder::record(&record_layout()).unwrap();
    let schema = match &physical.rel_type {
        Some(RelType::Read(read)) => read.base_schema.clone().unwrap(),
        _ => unreachable!(),
    };
    PlanBuilder::new().root(local_file(uri, schema, &physical).unwrap(), names(&["x"]))
}

fn physical(data: &[u8]) -> PhysicalInput {
    PhysicalInput::record(&record_layout(), data.to_vec()).unwrap()
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "loom_l2core_extended_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn uri(path: &Path) -> String {
    format!("file://{}", path.display())
}

fn grant(path: &Path, data: &[u8]) -> LocalFile {
    LocalFile::new(
        loom_source_ingress::regular_file(path),
        data.len() as u64,
        blake3::hash(data),
        physical(data),
    )
}

#[cfg(feature = "jit")]
#[test]
fn local_file_binding_defers_io_and_checks_regular_file_length_and_digest() {
    let temp = TempDir::new();
    let path = temp.join("input.bin");
    let uri = uri(&path);
    let data = [3_i32, 1, 2].map(i32::to_le_bytes).concat();
    let program = load(&local_plan(&uri));

    assert!(program
        .bind(&HostCatalog::new().with_local_file(&uri, grant(&path, &data)))
        .is_ok());
    let catalog = HostCatalog::new().with_local_file(&uri, grant(&path, &data));
    let error = program.run(&catalog, &RunLimits::default()).unwrap_err();
    assert_eq!(error.code(), "local_file_open");

    let denied = program
        .run_authorized(
            &catalog,
            Backend::Jit,
            &RunLimits::default(),
            &HostPolicy::default(),
        )
        .unwrap_err();
    assert_eq!(denied.code(), "policy_denied");

    fs::write(&path, &data).unwrap();
    let bound = program.bind(&catalog).unwrap();
    assert_eq!(
        bound.run(&RunLimits::default()).unwrap(),
        [[Cell::Int(3)], [Cell::Int(1)], [Cell::Int(2)]]
    );
    assert!(!bound.supports_streaming(Backend::Interpreter));
    assert_eq!(
        bound
            .stream(
                Backend::Interpreter,
                &RunLimits::default(),
                StreamOptions::default(),
            )
            .err()
            .unwrap()
            .code(),
        "unsupported_streaming"
    );
    assert_eq!(
        bound
            .run_authorized(Backend::Jit, &RunLimits::default(), &HostPolicy::portable(),)
            .unwrap()
            .rows,
        [[Cell::Int(3)], [Cell::Int(1)], [Cell::Int(2)]]
    );

    fs::write(&path, 9_i32.to_le_bytes()).unwrap();
    assert_eq!(
        bound.run(&RunLimits::default()).unwrap_err().code(),
        "local_file_length"
    );
    let wrong_length = HostCatalog::new().with_local_file(
        &uri,
        LocalFile::new(
            loom_source_ingress::regular_file(&path),
            4,
            blake3::hash(&data),
            physical(&data),
        ),
    );
    assert_eq!(
        program
            .run(&wrong_length, &RunLimits::default())
            .unwrap_err()
            .code(),
        "local_file_digest"
    );

    let directory = temp.join("directory");
    fs::create_dir(&directory).unwrap();
    let directory_uri = self::uri(&directory);
    let directory_program = load(&local_plan(&directory_uri));
    let catalog = HostCatalog::new().with_local_file(
        &directory_uri,
        LocalFile::new(
            loom_source_ingress::regular_file(&directory),
            0,
            blake3::hash(&[]),
            physical(&[]),
        ),
    );
    assert_eq!(
        directory_program
            .run(&catalog, &RunLimits::default())
            .unwrap_err()
            .code(),
        "local_file_not_regular"
    );
}

#[cfg(feature = "jit")]
#[test]
fn local_file_fetch_preserves_physical_binding_and_post_projection() {
    let temp = TempDir::new();
    let path = temp.join("input.bin");
    let uri = uri(&path);
    let data = [3_i32, 1, 2].map(i32::to_le_bytes).concat();
    fs::write(&path, &data).unwrap();

    let mut plan = local_plan(&uri);
    let input = root_rel_mut(&mut plan).clone();
    let projected = builder::project(fetch(input, 1, 1), vec![field(0)]).unwrap();
    *root_rel_mut(&mut plan) = projected;
    let program = load(&plan);
    let catalog = HostCatalog::new().with_local_file(&uri, grant(&path, &data));
    assert_eq!(
        program.run(&catalog, &RunLimits::default()).unwrap(),
        [[Cell::Int(1)]]
    );
}

#[test]
fn local_files_reject_extra_files_globs_directories_schemes_and_formats() {
    let temp = TempDir::new();
    let path = temp.join("input.bin");
    let uri = uri(&path);
    let original = local_plan(&uri);
    assert_eq!(
        Program::load(&original.encode_to_vec())
            .unwrap()
            .run(&HostCatalog::new(), &RunLimits::default())
            .unwrap_err()
            .code(),
        "missing_local_file"
    );

    let reject = |mut plan: Plan, edit: &dyn Fn(&mut LocalFiles)| {
        let Some(ReadType::LocalFiles(files)) = &mut read_mut(root_rel_mut(&mut plan)).read_type
        else {
            panic!("missing local files")
        };
        edit(files);
        assert!(Program::load(&plan.encode_to_vec()).is_err());
    };
    reject(original.clone(), &|files| {
        files.items.push(files.items[0].clone());
    });
    for path_type in [
        PathType::UriPath(uri.clone()),
        PathType::UriPathGlob(format!("{}/*", temp.0.display())),
        PathType::UriFolder(format!("file://{}/", temp.0.display())),
    ] {
        reject(original.clone(), &|files| {
            files.items[0].path_type = Some(path_type.clone());
        });
    }
    for invalid in [
        "https://example.com/input.bin".to_owned(),
        "/tmp/input.bin".to_owned(),
        "file://relative.bin".to_owned(),
        "file:///tmp/*.bin".to_owned(),
        "file:///tmp/".to_owned(),
    ] {
        reject(original.clone(), &|files| {
            files.items[0].path_type = Some(PathType::UriFile(invalid.clone()));
        });
    }
    reject(original.clone(), &|files| {
        files.items[0].file_format = Some(FileFormat::Parquet(ParquetReadOptions {}));
    });
    reject(original, &|files| {
        files.items[0].start = 1;
    });
}

#[test]
fn streaming_and_unsupported_relation_boundaries_are_explicit() {
    let physical = builder::record(&record_layout()).unwrap();
    let global = {
        let mut builder = PlanBuilder::new();
        let count = builder.measure("aggregate_generic", "count:", vec![], integer64(false));
        builder.root(
            aggregate(physical.clone(), vec![], vec![count]).unwrap(),
            names(&["count"]),
        )
    };
    let program = load(&global);
    let catalog = HostCatalog::new().with_input(1_i32.to_le_bytes());
    let bound = program.bind(&catalog).unwrap();
    assert!(!bound.supports_streaming(Backend::Interpreter));
    #[cfg(feature = "jit")]
    {
        assert!(bound.supports_streaming(Backend::Jit));
        assert_eq!(bound.run(&RunLimits::default()).unwrap(), [[Cell::Int(1)]]);
    }
    #[cfg(not(feature = "jit"))]
    assert_eq!(
        bound.run(&RunLimits::default()).unwrap_err().code(),
        "backend_unavailable"
    );

    let sort_plan = PlanBuilder::new().root(
        sort(physical, vec![(field(0), SortDirection::AscNullsLast)]),
        names(&["x"]),
    );
    let sort_program = load(&sort_plan);
    let bound = sort_program.bind(&catalog).unwrap();
    assert!(!bound.supports_streaming(Backend::Interpreter));
    #[cfg(feature = "jit")]
    {
        assert!(!bound.supports_streaming(Backend::Jit));
        assert_eq!(bound.run(&RunLimits::default()).unwrap(), [[Cell::Int(1)]]);
    }
    #[cfg(not(feature = "jit"))]
    assert_eq!(
        bound.run(&RunLimits::default()).unwrap_err().code(),
        "backend_unavailable"
    );

    for relation in [
        RelType::Join(Default::default()),
        RelType::Set(Default::default()),
        RelType::Window(Default::default()),
    ] {
        let mut plan = global_plan(vec![vec![int(1)]]);
        root_rel_mut(&mut plan).rel_type = Some(relation);
        assert_eq!(
            Program::load(&plan.encode_to_vec()).err().unwrap().code(),
            "unsupported_relation"
        );
    }
}

#[test]
#[cfg(feature = "jit")]
fn host_reader_is_lazy_and_reopened_per_run() {
    use std::sync::Arc;
    let reads = Arc::new(AtomicU64::new(0));
    let counter = reads.clone();
    let bytes = 27_i32.to_le_bytes();
    let grant = LocalFile::new(
        move || {
            counter.fetch_add(1, Ordering::Relaxed);
            Ok(Box::new(std::io::Cursor::new(bytes)))
        },
        4,
        blake3::hash(&bytes),
        physical(&bytes),
    );
    let uri = "file:///opaque/grant";
    let program = load(&local_plan(uri));
    let catalog = HostCatalog::new().with_local_file(uri, grant);
    let bound = program.bind(&catalog).unwrap();
    let short = RunLimits {
        max_input_bytes: 3,
        ..RunLimits::default()
    };
    assert!(bound.run(&short).is_err());
    assert_eq!(reads.load(Ordering::Relaxed), 0);
    for n in 1..=2 {
        assert_eq!(bound.run(&RunLimits::default()).unwrap(), [[Cell::Int(27)]]);
        assert_eq!(reads.load(Ordering::Relaxed), n);
    }
}
