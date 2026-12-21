#[cfg(feature = "jit")]
use loom_runtime::program::Op;
use loom_runtime::{
    builder::{self, cast, field, filter, if_then, literal, named, project, values, PlanBuilder},
    proto::{
        expression::literal::LiteralType,
        plan_rel,
        r#type::{self as ty, Nullability},
        read_rel::{ExtensionTable, LocalFiles, ReadType},
        rel::RelType,
        Expression, Plan, ReadRel, Rel, Type,
    },
    record::{record_field::Kind, record_input::Repeat, RecordField, RecordInput},
    Backend, Capability, Cell, Error, HostCatalog, HostPolicy, PhysicalInput, Program, Risk,
    RunLimits, Stage,
};
use prost::Message;
use prost_types::Any;

fn integer32(nullable: bool) -> Type {
    Type {
        kind: Some(ty::Kind::I32(ty::I32 {
            nullability: if nullable {
                Nullability::Nullable
            } else {
                Nullability::Required
            } as i32,
            ..Default::default()
        })),
    }
}

fn integer64() -> Type {
    Type {
        kind: Some(ty::Kind::I64(ty::I64 {
            nullability: Nullability::Required as i32,
            ..Default::default()
        })),
    }
}

fn boolean() -> Type {
    Type {
        kind: Some(ty::Kind::Bool(ty::Boolean {
            nullability: Nullability::Required as i32,
            ..Default::default()
        })),
    }
}

fn float32() -> Type {
    Type {
        kind: Some(ty::Kind::Fp32(ty::Fp32 {
            nullability: Nullability::Required as i32,
            ..Default::default()
        })),
    }
}

fn int(value: i32) -> Expression {
    literal(LiteralType::I32(value))
}

fn names(items: &[&str]) -> Vec<String> {
    items.iter().map(|name| (*name).into()).collect()
}

fn simple_values() -> Plan {
    PlanBuilder::new().root(
        values(
            builder::schema(names(&["n"]), vec![integer32(false)]),
            vec![vec![int(7)], vec![int(9)]],
        ),
        names(&["n"]),
    )
}

fn encoded(plan: &Plan) -> Vec<u8> {
    plan.encode_to_vec()
}

fn root_rel(plan: &Plan) -> &Rel {
    let Some(plan_rel::RelType::Root(root)) = &plan.relations[0].rel_type else {
        panic!("missing root")
    };
    root.input.as_ref().unwrap()
}

fn root_rel_mut(plan: &mut Plan) -> &mut Rel {
    let Some(plan_rel::RelType::Root(root)) = &mut plan.relations[0].rel_type else {
        panic!("missing root")
    };
    root.input.as_mut().unwrap()
}

fn read(rel: &Rel) -> &ReadRel {
    match &rel.rel_type {
        Some(RelType::Read(read)) => read,
        Some(RelType::Filter(filter)) => read(filter.input.as_ref().unwrap()),
        Some(RelType::Project(project)) => read(project.input.as_ref().unwrap()),
        _ => panic!("missing read"),
    }
}

fn read_mut(rel: &mut Rel) -> &mut ReadRel {
    match &mut rel.rel_type {
        Some(RelType::Read(read)) => read,
        Some(RelType::Filter(filter)) => read_mut(filter.input.as_mut().unwrap()),
        Some(RelType::Project(project)) => read_mut(project.input.as_mut().unwrap()),
        _ => panic!("missing read"),
    }
}

fn record_layout() -> RecordInput {
    RecordInput {
        row: vec![RecordField {
            name: "n".into(),
            kind: Kind::S4le as i32,
            ..Default::default()
        }],
        repeat: Repeat::Eos as i32,
        ..Default::default()
    }
}

fn error(result: loom_runtime::Result<Program>) -> Error {
    result.err().expect("plan must be rejected")
}

#[test]
fn canonical_virtual_table_roundtrip_metadata_and_execution() {
    let plan = simple_values();
    let bytes = encoded(&plan);
    let program = Program::load(&bytes).unwrap();
    assert_eq!(program.plan(), &plan);
    assert_eq!(program.encoded(), bytes);
    assert_eq!(program.hash(), &blake3::hash(&bytes));
    assert_eq!(program.schema().names, ["n"]);
    assert_eq!(program.schema().types, [integer32(false)]);
    assert!(program.requirements().capabilities.is_empty());
    assert!(program.requirements().functions.is_empty());
    let bounds = program.static_bounds();
    assert_eq!(bounds.max_steps, Some(4));
    assert_eq!(bounds.max_input_bytes, Some(0));
    assert_eq!(bounds.max_output_cells, Some(2));
    assert_eq!(bounds.max_scratch_bytes, Some(0));
    #[cfg(feature = "jit")]
    assert_eq!(
        program
            .run(&HostCatalog::new(), &RunLimits::default())
            .unwrap(),
        [[Cell::Int(7)], [Cell::Int(9)]]
    );
    #[cfg(not(feature = "jit"))]
    assert_eq!(
        program
            .run(&HostCatalog::new(), &RunLimits::default())
            .unwrap_err()
            .code(),
        "backend_unavailable"
    );
    assert_eq!(Plan::decode(program.encoded()).unwrap(), plan);

    let mut unknown = bytes.clone();
    unknown.extend([0xf8, 0x07, 0x01]);
    let err = error(Program::load(&unknown));
    assert_eq!(
        (err.stage(), err.code()),
        (Stage::Load, "noncanonical_plan")
    );
    assert_eq!(error(Program::load(&[])).code(), "invalid_plan_size");
    assert_eq!(
        error(Program::load(&vec![0; 64 * 1024 + 1])).code(),
        "invalid_plan_size"
    );

    let mut wrong = plan.clone();
    wrong.version.as_mut().unwrap().producer = "other".into();
    assert_eq!(
        error(Program::load(&encoded(&wrong))).code(),
        "unsupported_version"
    );
    let mut extra = plan;
    extra.relations.push(extra.relations[0].clone());
    assert_eq!(
        error(Program::load(&encoded(&extra))).code(),
        "invalid_root"
    );
}

#[test]
fn project_emit_filter_functions_case_cast_and_reordering_validate() {
    let input = values(
        builder::schema(names(&["a", "b"]), vec![integer32(false), integer32(false)]),
        vec![
            vec![int(1), int(30)],
            vec![int(2), int(20)],
            vec![int(3), int(10)],
        ],
    );
    let mut builder = PlanBuilder::new();
    let predicate = builder.function(
        "comparison",
        "gt:any_any",
        vec![field(0), int(1)],
        boolean(),
    );
    let add = builder.function(
        "arithmetic",
        "add:i32_i32",
        vec![field(0), int(10)],
        integer32(false),
    );
    let selected = if_then(
        vec![(predicate.clone(), cast(add.clone(), integer64()))],
        literal(LiteralType::I64(0)),
    );
    let filtered = filter(input, predicate);
    let projected = project(filtered, vec![field(1), field(0), add, selected]).unwrap();
    let plan = builder.root(projected, names(&["b", "a", "plus", "selected"]));
    let program = Program::load(&encoded(&plan)).unwrap();
    assert_eq!(
        program
            .run(&HostCatalog::new(), &RunLimits::default())
            .unwrap_err()
            .code(),
        "backend_unavailable"
    );
    assert_eq!(
        program.requirements().capabilities,
        [Capability::Compare, Capability::Arithmetic].into()
    );
    assert!(program.requirements().functions.contains_key("gt:any_any"));
    assert!(program.requirements().functions.contains_key("add:i32_i32"));

    let mut no_emit = plan.clone();
    let Some(RelType::Project(project)) = &mut root_rel_mut(&mut no_emit).rel_type else {
        panic!("missing project")
    };
    project.common = None;
    let err = error(Program::load(&encoded(&no_emit)));
    assert_eq!(err.code(), "invalid_emit", "{err}");

    let bad_filter = PlanBuilder::new().root(
        filter(
            values(
                builder::schema(names(&["n"]), vec![integer32(false)]),
                vec![vec![int(1)]],
            ),
            int(1),
        ),
        names(&["n"]),
    );
    let err = error(Program::load(&encoded(&bad_filter)));
    assert_eq!(err.code(), "invalid_filter", "{err}");
}

#[test]
fn record_input_executes_through_direct_jit() {
    let plan = PlanBuilder::new().root(builder::record(&record_layout()).unwrap(), names(&["n"]));
    let program = Program::load(&encoded(&plan)).unwrap();
    assert!(program
        .requirements()
        .capabilities
        .contains(&Capability::Decode));
    assert!(program.fallibility().risks.contains(&Risk::InvalidInput));
    assert!(HostPolicy::default().authorize(&program).is_err());
    HostPolicy::portable().authorize(&program).unwrap();
    assert_eq!(program.static_bounds().max_input_bytes, Some(64 << 20));
    let data = [1_i32, 2].map(|n| n.to_le_bytes()).concat();
    let catalog = HostCatalog::new().with_input(data);
    #[cfg(feature = "jit")]
    assert_eq!(
        program.run(&catalog, &RunLimits::default()).unwrap(),
        [[Cell::Int(1)], [Cell::Int(2)]]
    );
    #[cfg(not(feature = "jit"))]
    assert_eq!(
        program
            .run(&catalog, &RunLimits::default())
            .unwrap_err()
            .code(),
        "backend_unavailable"
    );
    let err = program
        .run(&HostCatalog::new(), &RunLimits::default())
        .unwrap_err();
    assert_eq!(
        (err.stage(), err.code()),
        (Stage::BindInput, "missing_input")
    );
}

#[test]
fn fixed_record_empty_input_uses_jit_or_reports_unavailable() {
    let read = builder::record(&record_layout()).unwrap();
    let projected = project(read.clone(), vec![field(0)]).unwrap();
    let mut builder = PlanBuilder::new();
    let condition = builder.function(
        "comparison",
        "gt:any_any",
        vec![field(0), int(1)],
        boolean(),
    );
    let filtered = builder.root(filter(read, condition), names(&["n"]));
    let projected = PlanBuilder::new().root(projected, names(&["n"]));
    let data = [1_i32, 2].map(|n| n.to_le_bytes()).concat();

    for (plan, _expected) in [
        (projected, vec![vec![Cell::Int(1)], vec![Cell::Int(2)]]),
        (filtered, vec![vec![Cell::Int(2)]]),
    ] {
        let program = Program::load(&encoded(&plan)).unwrap();
        let empty = HostCatalog::new().with_input([]);
        assert_eq!(
            program
                .preflight(&empty, Backend::Interpreter)
                .unwrap_err()
                .code(),
            "backend_unavailable"
        );
        #[cfg(feature = "jit")]
        {
            assert_eq!(
                program.preflight(&empty, Backend::Auto).unwrap(),
                Backend::Jit
            );
            assert!(program
                .run(&empty, &RunLimits::default())
                .unwrap()
                .is_empty());
        }
        #[cfg(not(feature = "jit"))]
        assert_eq!(
            program
                .run(&empty, &RunLimits::default())
                .unwrap_err()
                .code(),
            "backend_unavailable"
        );

        let truncated = HostCatalog::new().with_input([0, 0, 0]);
        assert!(program.run(&truncated, &RunLimits::default()).is_err());
        let nonempty = HostCatalog::new().with_input(data.clone());
        #[cfg(feature = "jit")]
        assert_eq!(
            program.run(&nonempty, &RunLimits::default()).unwrap(),
            _expected
        );
        #[cfg(not(feature = "jit"))]
        assert_eq!(
            program
                .run(&nonempty, &RunLimits::default())
                .unwrap_err()
                .code(),
            "backend_unavailable"
        );
    }
}

#[cfg(feature = "jit")]
#[test]
fn fixed_record_empty_aggregates_finish_with_sql_semantics() {
    let read = builder::record(&record_layout()).unwrap();
    let mut global_builder = PlanBuilder::new();
    let count = global_builder.measure("aggregate_generic", "count:", vec![], integer64());
    let min = global_builder.measure("arithmetic", "min:i32", vec![field(0)], integer32(true));
    let max = global_builder.measure("arithmetic", "max:i32", vec![field(0)], integer32(true));
    let global = global_builder.root(
        builder::aggregate(read.clone(), vec![], vec![count, min, max]).unwrap(),
        names(&["n", "lo", "hi"]),
    );
    let mut grouped_builder = PlanBuilder::new();
    let count = grouped_builder.measure("aggregate_generic", "count:", vec![], integer64());
    let grouped = grouped_builder.root(
        builder::aggregate(read, vec![field(0)], vec![count]).unwrap(),
        names(&["n", "count"]),
    );
    let empty = HostCatalog::new().with_input([]);
    assert_eq!(
        Program::load(&encoded(&global))
            .unwrap()
            .run(&empty, &RunLimits::default())
            .unwrap(),
        [[Cell::Int(0), Cell::Null, Cell::Null]]
    );
    assert!(Program::load(&encoded(&grouped))
        .unwrap()
        .run(&empty, &RunLimits::default())
        .unwrap()
        .is_empty());

    let truncated = HostCatalog::new().with_input([0, 0, 0]);
    for plan in [&global, &grouped] {
        assert!(Program::load(&encoded(plan))
            .unwrap()
            .run(&truncated, &RunLimits::default())
            .is_err());
    }
}

#[cfg(feature = "jit")]
#[test]
fn decode_input_executes_stateful_rows() {
    use Op::*;
    let plan = PlanBuilder::new().root(
        builder::decode(&[ReadI32Le], &[Previous, ReadI8, Add]).unwrap(),
        names(&["value"]),
    );
    let program = Program::load(&encoded(&plan)).unwrap();
    let data = [42, 0, 0, 0, 1, 2];
    let catalog = HostCatalog::new().with_input(data);
    assert_eq!(
        program.run(&catalog, &RunLimits::default()).unwrap(),
        [[Cell::Int(42)], [Cell::Int(43)], [Cell::Int(45)]]
    );
}

#[test]
fn named_table_binding_replaces_only_physical_read_type() {
    let physical = PhysicalInput::record(
        &record_layout(),
        [4_i32, 8].map(|n| n.to_le_bytes()).concat(),
    )
    .unwrap();
    let physical_rel = builder::record(&record_layout()).unwrap();
    let schema = read(&physical_rel).base_schema.clone().unwrap();
    let logical = project(named(names(&["db", "sensor"]), schema), vec![field(0)]).unwrap();
    let plan = PlanBuilder::new().root(logical, names(&["n"]));
    let program = Program::load(&encoded(&plan)).unwrap();
    let original_hash = *program.hash();

    let err = program
        .run(&HostCatalog::new(), &RunLimits::default())
        .unwrap_err();
    assert_eq!(
        (err.stage(), err.code()),
        (Stage::BindInput, "missing_table")
    );
    let mut catalog = HostCatalog::new();
    catalog.insert_named(names(&["db", "sensor"]), physical);
    let bound = program.bind(&catalog).unwrap();
    assert_eq!(
        bound.plan().version.as_ref().unwrap().producer,
        builder::PRODUCER
    );
    assert!(bound
        .requirements()
        .capabilities
        .contains(&Capability::Decode));
    assert!(bound.fallibility().risks.contains(&Risk::InvalidInput));
    assert_eq!(bound.static_bounds().max_input_bytes, Some(64 << 20));
    #[cfg(feature = "jit")]
    assert_eq!(
        bound.run(&RunLimits::default()).unwrap(),
        [[Cell::Int(4)], [Cell::Int(8)]]
    );
    #[cfg(not(feature = "jit"))]
    assert_eq!(
        bound.run(&RunLimits::default()).unwrap_err().code(),
        "backend_unavailable"
    );

    let original_read_type = read(root_rel(program.plan())).read_type.clone();
    let mut normalized = bound.plan().clone();
    normalized.version = program.plan().version.clone();
    normalized.expected_type_urls = program.plan().expected_type_urls.clone();
    read_mut(root_rel_mut(&mut normalized)).read_type = original_read_type;
    assert_eq!(&normalized, program.plan());
    assert_eq!(program.encoded(), encoded(&plan));
    assert_eq!(*program.hash(), original_hash);
    assert!(matches!(
        read(root_rel(program.plan())).read_type,
        Some(ReadType::NamedTable(_))
    ));
}

#[test]
fn named_table_schema_mismatch_fails_before_execution() {
    let logical = named(
        names(&["sensor"]),
        builder::schema(names(&["n"]), vec![integer64()]),
    );
    let program =
        Program::load(&encoded(&PlanBuilder::new().root(logical, names(&["n"])))).unwrap();
    let catalog = HostCatalog::new().with_table(
        "sensor",
        PhysicalInput::record(&record_layout(), 1_i32.to_le_bytes()).unwrap(),
    );
    let err = program.bind(&catalog).unwrap_err();
    assert_eq!(
        (err.stage(), err.code()),
        (Stage::BindInput, "schema_mismatch")
    );
}

#[test]
fn unsupported_relations_and_sources_are_rejected() {
    for relation in [
        RelType::Join(Default::default()),
        RelType::Set(Default::default()),
        RelType::Window(Default::default()),
    ] {
        let mut plan = simple_values();
        root_rel_mut(&mut plan).rel_type = Some(relation.clone());
        let result = Program::load(&encoded(&plan));
        assert!(result.is_err(), "relation should be rejected: {relation:?}");
        assert_eq!(result.err().unwrap().code(), "unsupported_relation");
    }

    let mut legacy = simple_values();
    read_mut(root_rel_mut(&mut legacy)).read_type =
        Some(ReadType::ExtensionTable(ExtensionTable {
            detail: Some(Any {
                type_url: "type.googleapis.com/loom.physical.v1.Kernel".into(),
                value: vec![],
            }),
        }));
    assert_eq!(
        error(Program::load(&encoded(&legacy))).code(),
        "unsupported_read"
    );

    let mut path = simple_values();
    read_mut(root_rel_mut(&mut path)).read_type = Some(ReadType::LocalFiles(LocalFiles::default()));
    assert_eq!(
        error(Program::load(&encoded(&path))).code(),
        "unsupported_read"
    );

    let bad_name = PlanBuilder::new().root(
        named(
            names(&["../secret"]),
            builder::schema(names(&["n"]), vec![integer32(false)]),
        ),
        names(&["n"]),
    );
    assert_eq!(
        error(Program::load(&encoded(&bad_name))).code(),
        "invalid_named_table"
    );
}

#[test]
fn fp32_loads_but_auto_has_no_interpreter_fallback() {
    let mut builder = PlanBuilder::new();
    let sum = builder.function(
        "arithmetic",
        "add:fp32_fp32",
        vec![
            literal(LiteralType::Fp32(1.0)),
            literal(LiteralType::Fp32(0.25)),
        ],
        float32(),
    );
    let fp32 = builder.root(
        values(
            builder::schema(names(&["x"]), vec![float32()]),
            vec![vec![sum]],
        ),
        names(&["x"]),
    );
    let program = Program::load(&encoded(&fp32)).unwrap();
    let error = program
        .run(&HostCatalog::new(), &RunLimits::default())
        .unwrap_err();
    assert_eq!(error.code(), "backend_unavailable");
}

#[cfg(feature = "jit")]
#[test]
fn errors_and_budgets_have_stable_stage_and_code_golden_values() {
    let program = Program::load(&encoded(&simple_values())).unwrap();
    let cases = [
        (
            RunLimits {
                max_steps: 0,
                ..RunLimits::default()
            },
            Stage::ResourceLimit,
            "step_budget",
            "resource_limit/step_budget: step budget exceeded",
        ),
        (
            RunLimits {
                max_output_cells: 0,
                ..RunLimits::default()
            },
            Stage::ResourceLimit,
            "output_cell_budget",
            "resource_limit/output_cell_budget: result cell budget exceeded",
        ),
        (
            RunLimits {
                max_output_bytes: 0,
                ..RunLimits::default()
            },
            Stage::ResourceLimit,
            "output_byte_budget",
            "resource_limit/output_byte_budget: materialization byte budget exceeded",
        ),
    ];
    for (limits, stage, code, display) in cases {
        let err = program.run(&HostCatalog::new(), &limits).unwrap_err();
        assert_eq!((err.stage(), err.code()), (stage, code));
        assert_eq!(err.to_string(), display);
    }

    let err = program
        .run(&HostCatalog::new().with_input([1]), &RunLimits::default())
        .unwrap_err();
    assert_eq!(
        (err.stage(), err.code()),
        (Stage::BindInput, "unexpected_input")
    );

    let record = Program::load(&encoded(
        &PlanBuilder::new().root(builder::record(&record_layout()).unwrap(), names(&["n"])),
    ))
    .unwrap();
    let err = record
        .run(
            &HostCatalog::new().with_input(1_i32.to_le_bytes()),
            &RunLimits {
                max_input_bytes: 3,
                ..RunLimits::default()
            },
        )
        .unwrap_err();
    assert_eq!(
        (err.stage(), err.code()),
        (Stage::ResourceLimit, "input_budget")
    );
    let err = record
        .run(
            &HostCatalog::new().with_input([0, 0, 0]),
            &RunLimits::default(),
        )
        .unwrap_err();
    assert_eq!((err.stage(), err.code()), (Stage::Execute, "execution"));
}

mod aggregate_policy {
    use super::*;

    fn sensor() -> RecordInput {
        RecordInput {
            row: ["private_id", "reading"]
                .map(|name| RecordField {
                    name: name.into(),
                    kind: Kind::S4le as i32,
                    ..Default::default()
                })
                .to_vec(),
            ..record_layout()
        }
    }

    fn load(plan: Plan) -> Program {
        Program::load(&encoded(&plan)).unwrap()
    }

    fn reference() -> Program {
        load(PlanBuilder::new().root(builder::record(&sensor()).unwrap(), names(&["a", "b"])))
    }

    fn policy() -> HostPolicy {
        HostPolicy::portable()
            .with_aggregate_policy(&reference(), &["reading"], &["count", "min"])
            .unwrap()
    }

    fn minimum(mut producer: PlanBuilder, source: Rel, input: Expression) -> Program {
        let measure = producer.measure("arithmetic", "min:i32", vec![input], integer32(true));
        load(producer.root(
            builder::aggregate(source, vec![], vec![measure]).unwrap(),
            names(&["reading"]),
        ))
    }

    #[test]
    fn layout_and_grants_are_host_owned() {
        let trusted = reference();
        for (columns, functions) in [
            (vec![], vec!["count"]),
            (vec!["reading"], vec![]),
            (vec!["a"], vec!["count"]),
            (vec!["reading", "reading"], vec!["min"]),
            (vec!["reading"], vec!["sum", "sum"]),
            (vec!["reading"], vec!["add"]),
        ] {
            assert!(HostPolicy::portable()
                .with_aggregate_policy(&trusted, &columns, &functions)
                .is_err());
        }
        assert!(HostPolicy::portable()
            .with_aggregate_policy(&load(simple_values()), &["n"], &["count"])
            .is_err());
        assert!(policy().authorize(&trusted).is_err()); // Raw rows.
        let mut changed = sensor();
        changed.row[1].kind = Kind::S4be as i32;
        let forged = minimum(
            PlanBuilder::new(),
            builder::record(&changed).unwrap(),
            field(1),
        );
        assert!(policy().authorize(&forged).is_err());
    }

    #[test]
    fn alias_cast_arithmetic_and_case_follow_physical_field_indices() {
        for source in [0, 1] {
            let mut p = PlanBuilder::new();
            let input = builder::record(&sensor()).unwrap();
            let projected = project(input, vec![field(source)]).unwrap();
            let add = p.function(
                "arithmetic",
                "add:i32_i32",
                vec![field(0), int(1)],
                integer32(false),
            );
            let projected = project(projected, vec![add]).unwrap();
            let candidate = minimum(p, projected, field(0));
            assert_eq!(policy().authorize(&candidate).is_ok(), source == 1);
            let mut p = PlanBuilder::new();
            let test = p.function(
                "comparison",
                "gte:any_any",
                vec![field(source), int(20)],
                boolean(),
            );
            let case = if_then(
                vec![(test, cast(field(1), integer64()))],
                literal(LiteralType::I64(0)),
            );
            let input = project(builder::record(&sensor()).unwrap(), vec![case]).unwrap();
            let count = p.measure("aggregate_generic", "count:", vec![], integer64());
            // Even a discarded projection is evaluated and could fail on private data.
            let candidate = load(p.root(
                builder::aggregate(input, vec![], vec![count]).unwrap(),
                names(&["n"]),
            ));
            assert_eq!(policy().authorize(&candidate).is_ok(), source == 1);
        }
    }

    #[test]
    fn grouping_filters_measures_and_reauthorization() {
        let read = builder::record(&sensor()).unwrap();
        let mut p = PlanBuilder::new();
        let test = p.function(
            "comparison",
            "gte:any_any",
            vec![field(0), int(20)],
            boolean(),
        );
        let candidate = minimum(p, filter(read.clone(), test), field(1));
        let granted = HostCatalog::new().with_policy(policy()).with_input([]);
        assert_eq!(
            candidate.bind(&granted).err().unwrap().code(),
            "policy_denied"
        );
        let open = HostCatalog::new().with_input([]);
        let bound = candidate.bind(&open).unwrap();
        assert_eq!(
            bound
                .run_authorized(Backend::Jit, &RunLimits::default(), &policy())
                .unwrap_err()
                .code(),
            "policy_denied"
        );
        let mut p = PlanBuilder::new();
        let count = p.measure("aggregate_generic", "count:", vec![], integer64());
        let grouped = load(p.root(
            builder::aggregate(read.clone(), vec![field(1)], vec![count]).unwrap(),
            names(&["reading", "n"]),
        ));
        assert!(policy().authorize(&grouped).is_err());
        let allowed = minimum(PlanBuilder::new(), read.clone(), field(1));
        assert!(policy().authorize(&allowed).is_ok());
        assert!(policy()
            .with_functions(&["count:"])
            .unwrap()
            .authorize(&allowed)
            .is_err());
        let mut p = PlanBuilder::new();
        let max = p.measure("arithmetic", "max:i32", vec![field(1)], integer32(true));
        let blocked = load(p.root(
            builder::aggregate(read, vec![], vec![max]).unwrap(),
            names(&["min"]),
        ));
        assert!(policy().authorize(&blocked).is_err());
    }
}
