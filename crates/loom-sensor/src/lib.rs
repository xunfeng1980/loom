//! One task per pipe. Input is eight snapshot bytes followed by one canonical
//! Substrait L2S1 plan through EOF. No names, URLs, access tokens or host policy.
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
    Cell, HostCatalog, Program as L2Program, RunLimits, MAX_PLAN_BYTES,
};

pub const SIZE: usize = 8;
pub const MAX_FRAME: usize = SIZE + MAX_PLAN_BYTES;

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

pub fn request(program: &Program, data: &[u8; SIZE]) -> Check<Vec<u8>> {
    let bytes = program.0.encoded();
    if bytes.len() > MAX_FRAME - SIZE {
        return Err("sandbox_size");
    }
    let mut frame = data.to_vec();
    frame.extend(bytes);
    Ok(frame)
}

pub fn process(frame: &[u8]) -> Check<u8> {
    if !(SIZE..=MAX_FRAME).contains(&frame.len()) {
        return Err("sandbox_size");
    }
    let (data, plan) = frame.split_at(SIZE);
    let program = Program::load(plan).map_err(|_| "sandbox_ir")?;
    verify(&program, u64::MAX, 1)?;
    match evaluate(&program, data.try_into().unwrap()) {
        Ok(Status::Ok) => Ok(b'O'),
        Ok(Status::Alert) => Ok(b'A'),
        Err("output_status") => Ok(b'V'),
        Err("output_shape") => Ok(b'S'),
        Err(_) => Ok(b'E'),
    }
}

/// Require an exact reply, including EOF, before considering any release.
pub fn response(bytes: &[u8]) -> Check<Status> {
    match bytes {
        b"O" => Ok(Status::Ok),
        b"A" => Ok(Status::Alert),
        b"V" => Err("output_status"),
        b"S" => Err("output_shape"),
        b"E" => Err("ir_execution"),
        _ => Err("sandbox_protocol"),
    }
}

/// Docker must start the executable before we can prohibit open and exec.
/// Install on this single thread before reading any bytes. No thread creation
/// or other program execution is permitted after this point.
#[cfg(target_os = "linux")]
pub fn lock_down() -> Result<(), Box<dyn std::error::Error>> {
    use seccompiler::{BpfProgram, SeccompAction, SeccompFilter};
    let allowed = [
        libc::SYS_read,
        libc::SYS_readv,
        libc::SYS_write,
        libc::SYS_writev,
        libc::SYS_exit,
        libc::SYS_exit_group,
        libc::SYS_close,
        libc::SYS_brk,
        libc::SYS_mmap,
        libc::SYS_munmap,
        libc::SYS_mremap,
        libc::SYS_madvise,
        libc::SYS_futex,
        libc::SYS_getrandom,
        libc::SYS_clock_gettime,
        libc::SYS_rt_sigreturn,
        libc::SYS_sigaltstack,
        libc::SYS_rt_sigprocmask,
        libc::SYS_rt_sigaction,
    ];
    let filter: BpfProgram = SeccompFilter::new(
        allowed.into_iter().map(|nr| (nr, vec![])).collect(),
        SeccompAction::Errno(libc::EPERM as u32),
        SeccompAction::Allow,
        std::env::consts::ARCH.try_into()?,
    )?
    .try_into()?;
    seccompiler::apply_filter(&filter)?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn lock_down() -> Result<(), Box<dyn std::error::Error>> {
    Err("the isolated worker requires Linux".into())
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
    fn one_program_one_reply() {
        let program = fixture();
        assert!(program
            .content_hash()
            .bytes()
            .all(|b| b.is_ascii_hexdigit()));
        assert_eq!(program.content_hash().len(), 64);
        verify(&program, 100, 1).unwrap();
        assert_eq!(verify(&program, 0, 1), Err("compute_budget"));
        assert_eq!(verify(&program, 100, 0), Err("compute_budget"));

        let mut frame = request(&program, &[0; SIZE]).unwrap();
        assert_eq!(&frame[..SIZE], &[0; SIZE]);
        assert_eq!(&frame[SIZE..], FIXTURE);
        assert_eq!(process(&frame), Ok(b'O'));
        frame[7] = 0x80;
        assert_eq!(process(&frame), Ok(b'A'));

        let mut old_frame = [0; SIZE].to_vec();
        old_frame.extend_from_slice(b"L2IR\x01\x00");
        assert_eq!(process(&old_frame), Err("sandbox_ir"));
        frame.push(0);
        assert_eq!(process(&frame), Err("sandbox_ir"));
        assert!(process(&frame[..7]).is_err());
        assert!(process(&vec![0; MAX_FRAME + 1]).is_err());

        let mut wide = sensor_layout();
        wide.row.push(RecordField {
            name: "extra".into(),
            kind: record_field::Kind::U1 as i32,
            ..Default::default()
        });
        let wide = Program::load(&replace_input(&wide)).unwrap();
        assert_eq!(verify(&wide, 100, 1), Err("ir_input"));
        assert_eq!(
            process(&request(&wide, &[0; SIZE]).unwrap()),
            Err("ir_input")
        );

        let mut invalid_status = FIXTURE.to_vec();
        let offset = invalid_status
            .windows(5)
            .position(|bytes| bytes == b"ALERT")
            .unwrap();
        invalid_status[offset..offset + 5].copy_from_slice(b"BAD!!");
        let mut negative = [0; SIZE];
        negative[7] = 0x80;
        assert_eq!(
            evaluate(&Program::load(&invalid_status).unwrap(), &negative),
            Err("output_status")
        );
        for bytes in [b"".as_slice(), b"?", b"AA", b"O\n", b"Asecret"] {
            assert_eq!(response(bytes), Err("sandbox_protocol"));
        }
    }
}
