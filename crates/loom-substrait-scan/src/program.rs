//! A bounded fold over an immutable byte stream. The loop, input cursor and
//! output index belong to the runtime. Programs can only operate on i32s.
pub use super::wire::decode_scan::Op;
use super::{check_envelope, detail, parse, read_table, wire::DecodeScan, Field, Kind};
use prost::Message;

const URL: &str = "type.googleapis.com/loom.scan.v1.DecodeScan";
pub const MAX_OPS: usize = 16;
const MAX_ROWS: u64 = 4 * 1024 * 1024;
const MAX_INPUT: u64 = 64 * 1024 * 1024;

pub struct Program {
    pub first: Vec<Op>,
    pub next: Vec<Op>,
    pub rows: u64,
    pub size: u64,
    pub hash: blake3::Hash,
}

fn verify_row(raw: &[i32], has_previous: bool) -> Result<(Vec<Op>, u64), String> {
    if raw.is_empty() || raw.len() > MAX_OPS {
        return Err("invalid instruction count".into());
    }
    let mut stack = 0;
    let mut width = 0;
    let mut ops = Vec::with_capacity(raw.len());
    for &code in raw {
        let op = Op::try_from(code).map_err(|_| "unknown operation")?;
        match op {
            Op::ReadI8 | Op::ReadU8 => width += 1,
            Op::ReadI16Le => width += 2,
            Op::ReadI32Le => width += 4,
            Op::Previous if has_previous => (),
            Op::Previous | Op::Invalid => return Err("invalid operand".into()),
            Op::Add | Op::Sub | Op::Xor => {
                if stack < 2 {
                    return Err("stack underflow".into());
                }
                stack -= 2;
            }
        }
        stack += 1;
        ops.push(op);
    }
    if stack != 1 || width == 0 {
        return Err("each row must consume input and emit one value".into());
    }
    Ok((ops, width))
}

fn field() -> Field {
    Field {
        name: "value".into(),
        kind: Kind::I32,
        dimension: 0,
        nullable: false,
    }
}

pub fn verify(bytes: &[u8]) -> Result<Program, String> {
    let plan = parse(bytes)?;
    let read = read_table(&plan).ok_or("missing root read")?;
    let any = detail(read, URL)?;
    check_envelope(&plan, &[field()], any)?;
    let scan = DecodeScan::decode(&any.value[..]).map_err(|e| e.to_string())?;
    if scan.encoded_len() != any.value.len()
        || !(1..=MAX_ROWS).contains(&scan.rows)
        || scan.file_size > MAX_INPUT
    {
        return Err("invalid program or stream budget".into());
    }
    let hash = blake3::Hash::from_slice(&scan.file_blake3).map_err(|e| e.to_string())?;
    let (first, head) = verify_row(&scan.first, false)?;
    let (next, stride) = verify_row(&scan.next, true)?;
    // Both widths are <= 4 * MAX_OPS and rows is already bounded.
    if head + (scan.rows - 1) * stride != scan.file_size {
        return Err("program does not consume exactly the declared file".into());
    }
    Ok(Program {
        first,
        next,
        rows: scan.rows,
        size: scan.file_size,
        hash,
    })
}

#[cfg(test)]
mod tests {
    use super::super::envelope;
    use super::*;

    fn sample() -> DecodeScan {
        DecodeScan {
            file_size: 7,
            file_blake3: vec![0; 32],
            rows: 4,
            first: vec![Op::ReadI32Le as i32],
            next: vec![Op::Previous as i32, Op::ReadI8 as i32, Op::Add as i32],
        }
    }

    fn bytes(scan: DecodeScan) -> Vec<u8> {
        envelope(&[field()], scan.encode_to_vec(), "fixture".into(), URL)
            .unwrap()
            .encode_to_vec()
    }

    #[test]
    fn verifies_consumption_and_domains() {
        let p = verify(&bytes(sample())).unwrap();
        assert_eq!(p.next, [Op::Previous, Op::ReadI8, Op::Add]);
        for rows in [0, 3, 5, MAX_ROWS + 1, u64::MAX] {
            assert!(verify(&bytes(DecodeScan { rows, ..sample() })).is_err());
        }
        let mut scan = sample();
        scan.file_blake3.pop();
        assert!(verify(&bytes(scan)).is_err());
        assert!(super::super::decode(&bytes(sample())).is_err());
    }

    #[test]
    fn rejects_invalid_stack_and_state() {
        use Op::*;
        for bad in [
            vec![],
            vec![0],
            vec![99],
            vec![Previous as i32],
            vec![ReadI8 as i32, Add as i32],
            vec![ReadI8 as i32, ReadU8 as i32],
            vec![ReadU8 as i32; MAX_OPS + 1],
        ] {
            assert!(verify_row(&bad, true).is_err());
        }
        assert!(verify_row(&sample().next, false).is_err());
        assert_eq!(
            verify_row(&[ReadI16Le as i32, ReadU8 as i32, Sub as i32], false)
                .unwrap()
                .1,
            3
        );
    }
}
