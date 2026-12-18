use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};
use substrait_l2core::{
    proto::{
        expression::{
            field_reference::{ReferenceType, RootType},
            literal::LiteralType,
            reference_segment::ReferenceType as SegmentType,
            RexType,
        },
        extensions::simple_extension_declaration::MappingType,
        function_argument::ArgType,
        plan_rel,
        r#type::Kind,
        read_rel::ReadType,
        rel::RelType,
        rel_common::EmitKind,
        Expression, Plan, Rel, Type,
    },
    Cell, Error, HostCatalog, Program, RunLimits,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum KType {
    I32,
    I64,
    Bool,
}

impl KType {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::I32 => "i32",
            Self::I64 => "i64",
            Self::Bool => "bool",
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub struct Trace {
    pub status: String,
    pub steps: i64,
    pub values: String,
}

impl Trace {
    pub fn success(steps: i64, values: &str) -> Self {
        Self {
            status: "ok".into(),
            steps,
            values: values.into(),
        }
    }

    pub fn error(status: &str) -> Self {
        Self {
            status: status.into(),
            steps: -1,
            values: "[]".into(),
        }
    }
}

pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crate must be at crates/substrait-l2core")
        .to_path_buf()
}

fn unsupported(message: impl Into<String>) -> String {
    format!("unsupported L2S1 K construct: {}", message.into())
}

pub(super) fn ktype(ty: Option<&Type>) -> Result<KType, String> {
    match ty.and_then(|ty| ty.kind.as_ref()) {
        Some(Kind::I32(_)) => Ok(KType::I32),
        Some(Kind::I64(_)) => Ok(KType::I64),
        Some(Kind::Bool(_)) => Ok(KType::Bool),
        Some(other) => Err(unsupported(format!("type {other:?}"))),
        None => Err(unsupported("missing type")),
    }
}

struct Serializer<'a> {
    plan: &'a Plan,
}

impl<'a> Serializer<'a> {
    fn signature(&self, anchor: u32) -> Result<&'a str, String> {
        let declaration = self
            .plan
            .extensions
            .get(anchor as usize)
            .ok_or_else(|| unsupported(format!("unknown function anchor {anchor}")))?;
        let Some(MappingType::ExtensionFunction(function)) = &declaration.mapping_type else {
            return Err(unsupported("non-function extension declaration"));
        };
        if function.function_anchor != anchor {
            return Err(unsupported("noncanonical function anchor"));
        }
        let urn = self
            .plan
            .extension_urns
            .get(function.extension_urn_reference as usize)
            .ok_or_else(|| unsupported("unknown extension URN"))?;
        let library = match function.name.split_once(':').map(|x| x.0) {
            Some("add" | "subtract" | "multiply") => "arithmetic",
            Some(
                "equal" | "not_equal" | "lt" | "lte" | "gt" | "gte" | "is_null" | "is_not_null",
            ) => "comparison",
            Some("not" | "and" | "or") => "boolean",
            _ => return Err(unsupported(format!("function {}", function.name))),
        };
        let expected = format!("extension:io.substrait:functions_{library}");
        if urn.urn != expected {
            return Err(unsupported(format!(
                "function {} has wrong extension URN {}",
                function.name, urn.urn
            )));
        }
        Ok(&function.name)
    }

    fn expression(
        &self,
        expression: &Expression,
        columns: &[KType],
    ) -> Result<(String, KType), String> {
        let rex = expression
            .rex_type
            .as_ref()
            .ok_or_else(|| unsupported("missing expression"))?;
        match rex {
            RexType::Literal(literal) => match literal.literal_type.as_ref() {
                Some(LiteralType::I32(value)) => Ok((format!("i32({value})"), KType::I32)),
                Some(LiteralType::I64(value)) => Ok((format!("i64({value})"), KType::I64)),
                Some(LiteralType::Boolean(value)) => Ok((format!("bool({value})"), KType::Bool)),
                Some(LiteralType::Null(ty)) => {
                    let ty = ktype(Some(ty))?;
                    Ok((format!("null({})", ty.name()), ty))
                }
                Some(other) => Err(unsupported(format!("literal {other:?}"))),
                None => Err(unsupported("empty literal")),
            },
            RexType::Selection(selection) => {
                if !matches!(selection.root_type, Some(RootType::RootReference(_))) {
                    return Err(unsupported("non-root field reference"));
                }
                let Some(ReferenceType::DirectReference(segment)) = &selection.reference_type
                else {
                    return Err(unsupported("indirect field reference"));
                };
                let Some(SegmentType::StructField(field)) = &segment.reference_type else {
                    return Err(unsupported("non-struct field reference"));
                };
                if field.child.is_some() {
                    return Err(unsupported("nested field reference"));
                }
                let index = usize::try_from(field.field)
                    .map_err(|_| unsupported("negative field reference"))?;
                let ty = *columns
                    .get(index)
                    .ok_or_else(|| unsupported("field reference out of range"))?;
                Ok((format!("field({index})"), ty))
            }
            RexType::Cast(cast) => {
                let input = cast
                    .input
                    .as_deref()
                    .ok_or_else(|| unsupported("missing cast input"))?;
                let (text, from) = self.expression(input, columns)?;
                let to = ktype(cast.r#type.as_ref())?;
                if from != KType::I32 || to != KType::I64 {
                    return Err(unsupported(format!(
                        "cast {} to {}",
                        from.name(),
                        to.name()
                    )));
                }
                Ok((format!("cast64({text})"), KType::I64))
            }
            RexType::IfThen(if_then) => {
                let [branch] = if_then.ifs.as_slice() else {
                    return Err(unsupported("IF must have exactly one branch"));
                };
                let condition = branch
                    .r#if
                    .as_ref()
                    .ok_or_else(|| unsupported("missing IF condition"))?;
                let then = branch
                    .then
                    .as_ref()
                    .ok_or_else(|| unsupported("missing IF value"))?;
                let fallback = if_then
                    .r#else
                    .as_deref()
                    .ok_or_else(|| unsupported("missing IF fallback"))?;
                let (condition, condition_type) = self.expression(condition, columns)?;
                let (then, then_type) = self.expression(then, columns)?;
                let (fallback, fallback_type) = self.expression(fallback, columns)?;
                if condition_type != KType::Bool || then_type != fallback_type {
                    return Err(unsupported("ill-typed IF"));
                }
                Ok((format!("ite({condition},{then},{fallback})"), then_type))
            }
            RexType::ScalarFunction(function) => {
                let signature = self.signature(function.function_reference)?;
                let mut arguments = Vec::new();
                for argument in &function.arguments {
                    let Some(ArgType::Value(value)) = &argument.arg_type else {
                        return Err(unsupported("non-value function argument"));
                    };
                    arguments.push(self.expression(value, columns)?);
                }
                let unary = |name: &str, arguments: &[(String, KType)]| {
                    let [(text, _)] = arguments else {
                        return Err(unsupported(format!("{signature} arity")));
                    };
                    Ok((format!("{name}({text})"), KType::Bool))
                };
                let binary = |name: &str,
                              arguments: &[(String, KType)],
                              output: KType|
                 -> Result<(String, KType), String> {
                    let [(left, _), (right, _)] = arguments else {
                        return Err(unsupported(format!("{signature} arity")));
                    };
                    Ok((format!("{name}({left},{right})"), output))
                };
                match signature {
                    "is_null:any" => unary("isNull", &arguments),
                    "is_not_null:any" => unary("isNotNull", &arguments),
                    "not:bool" => unary("not", &arguments),
                    "and:bool" => binary("and", &arguments, KType::Bool),
                    "or:bool" => binary("or", &arguments, KType::Bool),
                    "equal:any_any" => binary("eq", &arguments, KType::Bool),
                    "not_equal:any_any" => binary("ne", &arguments, KType::Bool),
                    "lt:any_any" => binary("lt", &arguments, KType::Bool),
                    "lte:any_any" => binary("le", &arguments, KType::Bool),
                    "gt:any_any" => binary("gt", &arguments, KType::Bool),
                    "gte:any_any" => binary("ge", &arguments, KType::Bool),
                    "add:i32_i32" => binary("add32", &arguments, KType::I32),
                    "subtract:i32_i32" => binary("sub32", &arguments, KType::I32),
                    "multiply:i32_i32" => binary("mul32", &arguments, KType::I32),
                    "add:i64_i64" => binary("add64", &arguments, KType::I64),
                    "subtract:i64_i64" => binary("sub64", &arguments, KType::I64),
                    "multiply:i64_i64" => binary("mul64", &arguments, KType::I64),
                    _ => Err(unsupported(format!("function {signature}"))),
                }
            }
            _ => Err(unsupported(format!("expression {rex:?}"))),
        }
    }

    fn relation(&self, relation: &Rel) -> Result<(String, Vec<KType>), String> {
        match relation.rel_type.as_ref() {
            Some(RelType::Read(read)) => {
                let Some(ReadType::VirtualTable(table)) = &read.read_type else {
                    return Err(unsupported("only VirtualTable reads are modelled"));
                };
                let schema = read
                    .base_schema
                    .as_ref()
                    .and_then(|schema| schema.r#struct.as_ref())
                    .ok_or_else(|| unsupported("missing VirtualTable schema"))?;
                let types = schema
                    .types
                    .iter()
                    .map(|ty| ktype(Some(ty)))
                    .collect::<Result<Vec<_>, _>>()?;
                let mut rows = Vec::new();
                for row in &table.expressions {
                    if row.fields.len() != types.len() {
                        return Err(unsupported("VirtualTable row width mismatch"));
                    }
                    let mut fields = Vec::new();
                    for (field, expected) in row.fields.iter().zip(&types) {
                        let (text, actual) = self.expression(field, &[])?;
                        if actual != *expected {
                            return Err(unsupported("VirtualTable row type mismatch"));
                        }
                        fields.push(text);
                    }
                    rows.push(format!("row[{}]", fields.join(",")));
                }
                Ok((format!("read[{}]", rows.join(",")), types))
            }
            Some(RelType::Filter(filter)) => {
                let input = filter
                    .input
                    .as_deref()
                    .ok_or_else(|| unsupported("missing Filter input"))?;
                let (input, columns) = self.relation(input)?;
                let condition = filter
                    .condition
                    .as_deref()
                    .ok_or_else(|| unsupported("missing Filter condition"))?;
                let (condition, ty) = self.expression(condition, &columns)?;
                if ty != KType::Bool {
                    return Err(unsupported("non-boolean Filter condition"));
                }
                Ok((format!("filter({condition},{input})"), columns))
            }
            Some(RelType::Project(project)) => {
                let input = project
                    .input
                    .as_deref()
                    .ok_or_else(|| unsupported("missing Project input"))?;
                let (input, columns) = self.relation(input)?;
                let Some(EmitKind::Emit(emit)) = project
                    .common
                    .as_ref()
                    .and_then(|common| common.emit_kind.as_ref())
                else {
                    return Err(unsupported("Project requires explicit emit"));
                };
                let offset = i32::try_from(columns.len())
                    .map_err(|_| unsupported("Project input is too wide"))?;
                let count = i32::try_from(project.expressions.len())
                    .map_err(|_| unsupported("Project output is too wide"))?;
                if !emit
                    .output_mapping
                    .iter()
                    .copied()
                    .eq(offset..offset.saturating_add(count))
                {
                    return Err(unsupported("Project emit mapping changes the layout"));
                }
                let mut expressions = Vec::new();
                let mut output_types = Vec::new();
                for expression in &project.expressions {
                    let (text, ty) = self.expression(expression, &columns)?;
                    expressions.push(text);
                    output_types.push(ty);
                }
                Ok((
                    format!("project[{}]({input})", expressions.join(",")),
                    output_types,
                ))
            }
            Some(other) => Err(unsupported(format!("relation {other:?}"))),
            None => Err(unsupported("missing relation")),
        }
    }
}

pub fn serialize(program: &Program, limits: &RunLimits) -> Result<String, String> {
    let defaults = RunLimits::default();
    if limits.max_input_bytes != defaults.max_input_bytes
        || limits.max_output_bytes != defaults.max_output_bytes
        || limits.max_scratch_bytes != defaults.max_scratch_bytes
    {
        return Err(unsupported(
            "input, output-byte and scratch limits are outside the shared slice",
        ));
    }
    let [relation] = program.plan().relations.as_slice() else {
        return Err(unsupported("Plan must have one root"));
    };
    let Some(plan_rel::RelType::Root(root)) = &relation.rel_type else {
        return Err(unsupported("Plan relation is not a root"));
    };
    let input = root
        .input
        .as_ref()
        .ok_or_else(|| unsupported("missing root input"))?;
    let (relation, types) = Serializer {
        plan: program.plan(),
    }
    .relation(input)?;
    let root_types = program
        .schema()
        .types
        .iter()
        .map(|ty| ktype(Some(ty)))
        .collect::<Result<Vec<_>, _>>()?;
    if types != root_types {
        return Err(unsupported("root schema differs from relation output"));
    }
    Ok(format!(
        "l2s1({},{},{})\n",
        limits.max_steps, limits.max_output_cells, relation
    ))
}

fn render_cell(cell: &Cell, ty: &Type) -> Result<String, String> {
    let kind = ktype(Some(ty))?;
    match (cell, kind) {
        (Cell::Null, kind) => Ok(format!("null:{}", kind.name())),
        (Cell::Int(value), KType::I32) => {
            let value = i32::try_from(*value)
                .map_err(|_| format!("Rust produced out-of-range i32 value {value}"))?;
            Ok(format!("i32:{value}"))
        }
        (Cell::Int(value), KType::I64) => Ok(format!("i64:{value}")),
        (Cell::Bool(value), KType::Bool) => Ok(format!("bool:{value}")),
        (other, kind) => Err(format!(
            "Rust value {other:?} does not match root type {}",
            kind.name()
        )),
    }
}

fn render_rows(rows: &[Vec<Cell>], program: &Program) -> String {
    let rendered = rows
        .iter()
        .map(|row| {
            assert_eq!(row.len(), program.schema().types.len());
            let cells = row
                .iter()
                .zip(&program.schema().types)
                .map(|(cell, ty)| render_cell(cell, ty).unwrap())
                .collect::<Vec<_>>()
                .join(",");
            format!("[{cells}]")
        })
        .collect::<Vec<_>>()
        .join(",");
    format!("[{rendered}]")
}

fn run_with_steps(
    program: &Program,
    limits: &RunLimits,
    steps: usize,
) -> Result<Vec<Vec<Cell>>, Error> {
    program.run(
        &HostCatalog::new(),
        &RunLimits {
            max_steps: steps,
            ..*limits
        },
    )
}

fn minimal_successful_steps(program: &Program, limits: &RunLimits) -> i64 {
    let mut high = 0usize;
    loop {
        match run_with_steps(program, limits, high) {
            Ok(_) => break,
            Err(error) if error.code() == "step_budget" => {
                high = if high == 0 {
                    1
                } else {
                    high.checked_mul(2)
                        .expect("step budget exceeds observable usize range")
                };
                assert!(
                    high <= limits.max_steps,
                    "successful run has no successful step upper bound"
                );
            }
            Err(error) => panic!("non-step error during step measurement: {error}"),
        }
    }
    let mut low = 0usize;
    while low < high {
        let middle = low + (high - low) / 2;
        match run_with_steps(program, limits, middle) {
            Ok(_) => high = middle,
            Err(error) if error.code() == "step_budget" => low = middle + 1,
            Err(error) => panic!("non-step error during binary step measurement: {error}"),
        }
    }
    i64::try_from(low).expect("step count exceeds trace protocol")
}

pub fn rust_trace(program: &Program, limits: &RunLimits) -> Trace {
    match program.run(&HostCatalog::new(), limits) {
        Ok(rows) => {
            let values = render_rows(&rows, program);
            let steps = minimal_successful_steps(program, limits);
            Trace::success(steps, &values)
        }
        Err(error) => {
            assert!(
                matches!(
                    error.code(),
                    "step_budget" | "output_cell_budget" | "execution"
                ),
                "unexpected Rust execution error: {error}"
            );
            Trace::error(error.code())
        }
    }
}

fn output_cell<'a>(output: &'a str, name: &str) -> String {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let mut matches = output.match_indices(&open);
    let (start, _) = matches
        .next()
        .unwrap_or_else(|| panic!("krun output has no {open} cell:\n{output}"));
    assert!(matches.next().is_none(), "duplicate {open} cell:\n{output}");
    let rest = &output[start + open.len()..];
    let end = rest
        .find(&close)
        .unwrap_or_else(|| panic!("unterminated {open} cell:\n{output}"));
    rest[..end].trim().to_owned()
}

fn parse_k_output(output: &str) -> Trace {
    assert_eq!(
        output_cell(output, "k"),
        ".K",
        "K execution is stuck:\n{output}"
    );
    let status = output_cell(output, "status");
    assert!(
        matches!(
            status.as_str(),
            "ok" | "step_budget" | "output_cell_budget" | "execution"
        ),
        "unknown K status {status:?}:\n{output}"
    );
    let steps = output_cell(output, "steps")
        .parse::<i64>()
        .unwrap_or_else(|_| panic!("non-integer K steps:\n{output}"));
    let quoted = output_cell(output, "values");
    assert!(
        quoted.len() >= 2 && quoted.starts_with('"') && quoted.ends_with('"'),
        "K values are not one quoted string:\n{output}"
    );
    let values = quoted[1..quoted.len() - 1].to_owned();
    assert!(
        !values.is_empty()
            && values
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"[]:,-".contains(&byte)),
        "garbled K values {values:?}:\n{output}"
    );
    if status == "ok" {
        assert!(steps >= 0, "negative successful K steps:\n{output}");
    } else {
        assert_eq!(
            (steps, values.as_str()),
            (-1, "[]"),
            "failed K trace exposes partial output"
        );
    }
    let canonical = format!(
        "<T>\n  <k>\n    .K\n  </k>\n  <status>\n    {status}\n  </status>\n  <steps>\n    {steps}\n  </steps>\n  <values>\n    \"{values}\"\n  </values>\n</T>\n"
    );
    assert_eq!(
        output, canonical,
        "krun emitted garbage outside the trace protocol"
    );
    Trace {
        status,
        steps,
        values,
    }
}

pub fn k_trace(text: &str) -> Trace {
    let definition = repo_root().join("contrib/kloom/.build-l2s1");
    assert!(
        definition.join("definition.kore").is_file(),
        "K definition is missing: {}; run kompile contrib/kloom/src/l2s1.k --backend haskell -o contrib/kloom/.build-l2s1",
        definition.display()
    );
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let sequence = COUNTER.fetch_add(1, Ordering::SeqCst);
    let path = std::env::temp_dir().join(format!(
        "loom_l2s1_{}_{}.l2s1",
        std::process::id(),
        sequence
    ));
    std::fs::write(&path, text).expect("write temporary K input");
    let mut child = Command::new("krun")
        .arg(&path)
        .arg("--definition")
        .arg(&definition)
        .arg("--output")
        .arg("pretty")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|error| panic!("failed to execute strict krun from PATH: {error}"));
    let started = Instant::now();
    let status = loop {
        match child.try_wait().expect("wait for krun") {
            Some(status) => break status,
            None if started.elapsed() >= Duration::from_secs(30) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_file(&path);
                panic!("strict krun timed out after 30 seconds");
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    std::io::Read::read_to_end(&mut child.stdout.take().unwrap(), &mut stdout)
        .expect("read krun stdout");
    std::io::Read::read_to_end(&mut child.stderr.take().unwrap(), &mut stderr)
        .expect("read krun stderr");
    let _ = std::fs::remove_file(&path);
    let stdout = String::from_utf8(stdout).expect("krun stdout is not UTF-8");
    let stderr = String::from_utf8(stderr).expect("krun stderr is not UTF-8");
    assert!(
        status.success(),
        "strict krun exited with {status}: {stderr}\n{stdout}"
    );
    parse_k_output(&stdout)
}
