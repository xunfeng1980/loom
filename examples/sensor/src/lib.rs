//! Local evaluation for the host-checked sensor report example.
use serde::{Deserialize, Serialize};
use substrait_l2core::{
    builder,
    proto::{
        plan_rel,
        r#type::{Kind, Nullability},
        rel::RelType,
        ReadRel, Rel,
    },
    record::{record_field, record_input, RecordField, RecordInput},
    Cell, HostCatalog, Program as L2Program, RunLimits,
};

pub const SIZE: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Status {
    Ok,
    Alert,
}

type Check<T> = Result<T, &'static str>;

pub struct Program(L2Program);

impl Program {
    pub fn load(bytes: &[u8]) -> Check<Self> {
        L2Program::load(bytes).map(Self).map_err(|_| "invalid_ir")
    }

    pub fn content_hash(&self) -> String {
        self.0.hash().to_hex().to_string()
    }

    fn limits(&self) -> RunLimits {
        let bounds = self.0.static_bounds();
        RunLimits {
            max_steps: bounds.max_steps.unwrap_or(0),
            max_input_bytes: SIZE,
            max_output_cells: 1,
            max_output_bytes: 256,
            max_scratch_bytes: 0,
        }
    }
}

pub fn sensor_layout() -> RecordInput {
    RecordInput {
        row: ["a", "b"]
            .into_iter()
            .map(|name| RecordField {
                name: name.into(),
                kind: record_field::Kind::S4le as i32,
                ..Default::default()
            })
            .collect(),
        repeat: record_input::Repeat::Once as i32,
        ..Default::default()
    }
}

fn read(rel: Option<&Rel>) -> Check<&ReadRel> {
    let mut current = rel.ok_or("ir_input")?;
    loop {
        match current.rel_type.as_ref() {
            Some(RelType::Read(read)) => return Ok(read),
            Some(RelType::Filter(filter)) => {
                current = filter.input.as_deref().ok_or("ir_input")?;
            }
            Some(RelType::Project(project)) => {
                current = project.input.as_deref().ok_or("ir_input")?;
            }
            _ => return Err("ir_input"),
        }
    }
}

fn expected_read() -> Check<ReadRel> {
    let rel = builder::record(&sensor_layout()).map_err(|_| "ir_input")?;
    match rel.rel_type {
        Some(RelType::Read(read)) => Ok(*read),
        _ => Err("ir_input"),
    }
}

pub fn verify(program: &Program, max_steps: u64, max_rows: u64) -> Check<()> {
    if max_rows != 1 {
        return Err("compute_budget");
    }
    let [relation] = program.0.plan().relations.as_slice() else {
        return Err("ir_input");
    };
    let Some(plan_rel::RelType::Root(root)) = &relation.rel_type else {
        return Err("ir_input");
    };
    if read(root.input.as_ref())? != &expected_read()? {
        return Err("ir_input");
    }
    let schema = program.0.schema();
    let [name] = schema.names.as_slice() else {
        return Err("ir_shape");
    };
    let [ty] = schema.types.as_slice() else {
        return Err("ir_shape");
    };
    if name != "status"
        || !matches!(
            ty.kind,
            Some(Kind::String(ref string))
                if string.nullability == Nullability::Required as i32
        )
    {
        return Err("ir_shape");
    }
    let bounds = program.0.static_bounds();
    let steps = bounds.max_steps.ok_or("compute_budget")?;
    if u64::try_from(steps).unwrap_or(u64::MAX) > max_steps
        || bounds.max_output_cells != Some(1)
        || bounds.max_scratch_bytes != Some(0)
    {
        return Err("compute_budget");
    }
    Ok(())
}

pub fn evaluate(program: &Program, data: &[u8; SIZE]) -> Check<Status> {
    verify(program, u64::MAX, 1)?;
    let rows = program
        .0
        .run(
            &HostCatalog::new().with_input(data.as_slice()),
            &program.limits(),
        )
        .map_err(|_| "ir_execution")?;
    let [row] = rows.as_slice() else {
        return Err("output_shape");
    };
    let [Cell::Text(value)] = row.as_slice() else {
        return Err("output_shape");
    };
    match value.as_ref() {
        "OK" => Ok(Status::Ok),
        "ALERT" => Ok(Status::Alert),
        _ => Err("output_status"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message;
    use substrait_l2core::proto::Plan;

    const FIXTURE: &[u8] = include_bytes!("../../../assets/sensor-report/detect.plan");

    fn fixture() -> Program {
        Program::load(FIXTURE).unwrap()
    }

    fn replace_input(layout: &RecordInput) -> Vec<u8> {
        let mut plan = Plan::decode(FIXTURE).unwrap();
        let [relation] = plan.relations.as_mut_slice() else {
            panic!("missing root")
        };
        let Some(plan_rel::RelType::Root(root)) = &mut relation.rel_type else {
            panic!("missing root")
        };
        let Some(RelType::Project(project)) = &mut root.input.as_mut().unwrap().rel_type else {
            panic!("missing project")
        };
        let expression = project.expressions[0].clone();
        let input = builder::record(layout).unwrap();
        *root.input.as_mut().unwrap() = builder::project(input, vec![expression]).unwrap();
        plan.encode_to_vec()
    }

    #[test]
    fn local_evaluation() {
        let program = fixture();
        assert!(program
            .content_hash()
            .bytes()
            .all(|b| b.is_ascii_hexdigit()));
        assert_eq!(program.content_hash().len(), 64);
        verify(&program, 100, 1).unwrap();
        assert_eq!(verify(&program, 0, 1), Err("compute_budget"));
        assert_eq!(verify(&program, 100, 0), Err("compute_budget"));

        let mut negative = [0; SIZE];
        negative[7] = 0x80;
        assert_eq!(evaluate(&program, &[0; SIZE]), Err("ir_execution"));
        assert_eq!(evaluate(&program, &negative), Err("ir_execution"));

        let mut wide = sensor_layout();
        wide.row.push(RecordField {
            name: "extra".into(),
            kind: record_field::Kind::U1 as i32,
            ..Default::default()
        });
        let wide = Program::load(&replace_input(&wide)).unwrap();
        assert_eq!(verify(&wide, 100, 1), Err("ir_input"));

        let mut invalid_status = FIXTURE.to_vec();
        let offset = invalid_status
            .windows(5)
            .position(|bytes| bytes == b"ALERT")
            .unwrap();
        invalid_status[offset..offset + 5].copy_from_slice(b"BAD!!");
        assert_eq!(
            evaluate(&Program::load(&invalid_status).unwrap(), &negative),
            Err("ir_execution")
        );
    }
}
