//! One task per pipe. Input is eight snapshot bytes followed by one canonical
//! Substrait Kernel plan through EOF. No names, URLs, access tokens or host policy.
use arrow_array::{Array, StringArray};
use loom_ffi::interp::l2core_interp::{interpret_l2core, InputSlices};
use loom_ir_core::full_verifier::verify_l2_core;
use loom_ir_core::l2_core::{Capability, L2CoreProgram, L2DataType};
use loom_ir_core::substrait::{decode_l2core_program, encode_l2core_program};
use serde::{Deserialize, Serialize};

pub const SIZE: usize = 8;
pub const MAX_FRAME: usize = SIZE + 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Status {
    Ok,
    Alert,
}

type Check<T> = Result<T, &'static str>;

pub fn verify(program: &L2CoreProgram, max_steps: u64, max_rows: u64) -> Check<()> {
    let b = &program.resource_budget;
    if b.max_steps > max_steps
        || b.max_rows > max_rows
        || b.max_rows != 1
        || b.max_builder_events != 1
        || b.max_scratch_bytes != 0
        || b.max_input_bytes_read > SIZE as u64
    {
        return Err("compute_budget");
    }
    let [Capability::InputSlice(s), Capability::OutputBuilder(out)] =
        program.capabilities.as_slice()
    else {
        return Err("ir_capability");
    };
    if program.artifact_version != 1
        || program
            .required_features
            .iter()
            .any(|f| f != "l2core.copy.v0")
        || s.id != "sensor"
        || s.offset != 0
        || s.length != SIZE as u64
        || out.id != "status"
        || out.arrow_type != L2DataType::Utf8
        || out.nullable
        || out.max_events != 1
    {
        return Err("ir_capability");
    }
    if let Some(error) = verify_l2_core(program).first_error() {
        return Err(error.code.as_str());
    }
    Ok(())
}

/// Both execution modes use this interpreter on a verified program.
pub fn evaluate(program: &L2CoreProgram, data: &[u8; SIZE]) -> Check<Status> {
    let inputs = InputSlices::from([("sensor".into(), data.as_slice())]);
    let columns = interpret_l2core(program, &inputs).map_err(|_| "ir_execution")?;
    let [column] = columns.as_slice() else {
        return Err("output_shape");
    };
    let values = StringArray::from(column.data.clone());
    if values.len() != 1 || values.is_null(0) {
        return Err("output_shape");
    }
    match values.value(0) {
        "OK" => Ok(Status::Ok),
        "ALERT" => Ok(Status::Alert),
        _ => Err("output_status"),
    }
}

pub fn request(program: &L2CoreProgram, data: &[u8; SIZE]) -> Check<Vec<u8>> {
    let bytes = encode_l2core_program(program);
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
    let (data, ir) = frame.split_at(SIZE);
    let program = decode_l2core_program(ir).map_err(|_| "sandbox_ir")?;
    if encode_l2core_program(&program) != ir {
        return Err("sandbox_ir");
    }
    // The host already applied its private step budget to these exact bytes.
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

    #[test]
    fn one_program_one_reply() {
        let ir = include_str!("../../../assets/sensor-report/detect.ron");
        let program = ron::from_str(ir).unwrap();
        let mut frame = request(&program, &[0; SIZE]).unwrap();
        assert_eq!(&frame[..SIZE], &[0; SIZE]);
        assert_eq!(
            &frame[SIZE..],
            include_bytes!("../../../assets/sensor-report/detect.substrait")
        );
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
        let invalid = ron::from_str(&ir.replace("length: 8", "length: 9")).unwrap();
        assert_eq!(
            process(&request(&invalid, &[0; SIZE]).unwrap()),
            Err("ir_capability")
        );
        for bytes in [b"".as_slice(), b"?", b"AA", b"O\n", b"Asecret"] {
            assert_eq!(response(bytes), Err("sandbox_protocol"));
        }
    }
}
