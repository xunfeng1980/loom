//! Experimental physical kernels for the AnyBlox benchmark. The only way to
//! obtain a program is to validate an immutable input and instantiate a closed
//! template. These instructions are internal and have no wire representation.

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Encoding {
    RunEnds,
    PackedStatus,
    Fsst3,
}

pub(crate) const REGISTERS: usize = 8;
type Reg = usize;

#[derive(Clone, Copy)]
pub(crate) enum Width {
    Byte = 1,
    Word = 4,
    Symbol = 8,
}

impl Width {
    // A symbol is read from a u64 dictionary but written into a byte stream.
    pub(crate) fn output_stride(self) -> Self {
        match self {
            Self::Symbol => Self::Byte,
            other => other,
        }
    }
}

/// Indices are in buffer elements relative to a byte base. Loops execute at
/// least once. The templates below ensure progress and nonempty domains.
pub(crate) enum Op {
    Param(Reg, Slot),
    Set(Reg, usize),
    Inc(Reg, usize),
    Add(Reg, Reg),
    Load(Reg, Width, Slot, Reg),
    Store(Width, Slot, Reg, Reg),
    BitSelect(Reg, Reg, usize, u8, u8),
    IfEq(Reg, usize, Vec<Op>, Vec<Op>),
    RepeatUntil(Reg, Reg, Vec<Op>),
}

// The only runtime operands are integers checked by the encoding-specific
// binder. The code cache never stores file addresses or column lengths.
#[derive(Clone, Copy)]
#[repr(usize)]
pub(crate) enum Slot {
    Zero,
    Limit,
    Data,
    Lengths,
    Symbols,
    Offsets,
    ValidityCount,
    Out,
    DestOffsets,
    DestData,
}
pub(crate) const SLOT_COUNT: usize = Slot::DestData as usize + 1;
pub(crate) type Args = [usize; SLOT_COUNT];
fn arguments(limit: usize, data: usize) -> Args {
    let mut args = [0; SLOT_COUNT];
    args[Slot::Limit as usize] = limit;
    args[Slot::Data as usize] = data;
    args
}

#[derive(Clone)]
pub struct VerifiedKernel {
    encoding: Encoding,
    code: std::sync::Arc<[Op]>,
}

#[derive(Clone)]
pub struct Program<'a> {
    kernel: VerifiedKernel,
    input: &'a [u8],
    output_len: usize,
    args: Vec<Args>,
}

type Result<T> = std::result::Result<T, &'static str>;

fn word(input: &[u8], pos: usize) -> Result<usize> {
    let bytes = input.get(pos..pos + 4).ok_or("truncated word")?;
    Ok(u32::from_le_bytes(bytes.try_into().unwrap()) as usize)
}

// Verify register initialization on both paths. Each loop must have a
// stationary limit and an unconditional increment. Exact reachability of
// that limit follows from the input checks (strict run ends, complete escapes).
fn verify_block(ops: &[Op], initialized: &mut [bool; REGISTERS]) -> Result<[bool; REGISTERS]> {
    use Op::*;
    let mut writes = [false; REGISTERS];
    for op in ops {
        let read = |i: Reg| {
            if initialized.get(i) == Some(&true) {
                Ok(())
            } else {
                Err("uninitialized register")
            }
        };
        let dst = match *op {
            Set(d, _) | Param(d, _) => d,
            Inc(d, _) => {
                read(d)?;
                d
            }
            Add(d, s) => {
                read(d)?;
                read(s)?;
                d
            }
            Load(d, _, _, i) | BitSelect(d, i, _, _, _) => {
                read(i)?;
                d
            }
            Store(_, _, i, s) => {
                read(i)?;
                read(s)?;
                continue;
            }
            IfEq(i, _, ref yes, ref no) => {
                read(i)?;
                let mut other = *initialized;
                let a = verify_block(yes, initialized)?;
                let b = verify_block(no, &mut other)?;
                for j in 0..REGISTERS {
                    initialized[j] &= other[j];
                    writes[j] |= a[j] || b[j];
                }
                continue;
            }
            RepeatUntil(i, end, ref body) => {
                read(i)?;
                read(end)?;
                let changed = verify_block(body, initialized)?;
                if changed[end] || !body.iter().any(|op| matches!(op, Inc(r, 1) if *r == i)) {
                    return Err("invalid loop progress");
                }
                for j in 0..REGISTERS {
                    writes[j] |= changed[j];
                }
                continue;
            }
        };
        *initialized.get_mut(dst).ok_or("invalid register")? = true;
        writes[dst] = true;
    }
    Ok(writes)
}

impl VerifiedKernel {
    /// Closed templates fix the allowed accesses and induction variables.
    /// No external bytecode can be supplied to this verifier.
    pub fn verify(encoding: Encoding) -> Result<Self> {
        let code = template(encoding);
        verify_block(&code, &mut [false; REGISTERS])?;
        Ok(Self {
            encoding,
            code: code.into(),
        })
    }

    pub fn encoding(&self) -> Encoding {
        self.encoding
    }

    #[cfg(feature = "physical")]
    pub(crate) fn instructions(&self) -> &[Op] {
        &self.code
    }

    /// Validate each new byte slice, even on a machine-code cache hit.
    pub fn bind<'a>(&self, input: &'a [u8], rows: usize) -> Result<Program<'a>> {
        if usize::BITS < 64 || rows == 0 || rows > 4_194_304 || input.len() > 64 * 1024 * 1024 {
            return Err("batch outside physical kernel limits");
        }
        let (output_len, args) = match self.encoding {
            Encoding::RunEnds => run_ends(input, rows)?,
            Encoding::PackedStatus => packed(input, rows)?,
            Encoding::Fsst3 => fsst(input, rows)?,
        };
        Ok(Program {
            kernel: self.clone(),
            input,
            output_len,
            args,
        })
    }
}

impl<'a> Program<'a> {
    pub fn prepare(encoding: Encoding, input: &'a [u8], rows: usize) -> Result<Self> {
        VerifiedKernel::verify(encoding)?.bind(input, rows)
    }
    pub fn kernel(&self) -> &VerifiedKernel {
        &self.kernel
    }
    pub fn output_len(&self) -> usize {
        self.output_len
    }
    #[cfg(feature = "physical")]
    pub(crate) fn operands(&self) -> (&[u8], &[Args]) {
        (self.input, &self.args)
    }
    pub fn interpret(&self, output: &mut [u8]) -> Result<()> {
        if output.len() < self.output_len {
            return Err("short output");
        }
        for args in &self.args {
            execute(
                &self.kernel.code,
                args,
                self.input,
                output,
                &mut [0; REGISTERS],
            );
        }
        Ok(())
    }
}
fn execute(code: &[Op], args: &Args, input: &[u8], output: &mut [u8], r: &mut [usize; REGISTERS]) {
    use Op::*;
    for op in code {
        match *op {
            Param(dst, slot) => r[dst] = args[slot as usize],
            Set(dst, value) => r[dst] = value,
            Inc(dst, value) => r[dst] += value,
            Add(dst, src) => r[dst] += r[src],
            Load(dst, width, base, idx) => {
                let n = width as usize;
                let pos = args[base as usize] + n * r[idx];
                r[dst] = match width {
                    Width::Byte => input[pos] as usize,
                    Width::Word => word(input, pos).unwrap(),
                    Width::Symbol => {
                        u64::from_le_bytes(input[pos..pos + 8].try_into().unwrap()) as usize
                    }
                };
            }
            Store(width, base, idx, src) => {
                let n = width as usize;
                let pos = args[base as usize] + width.output_stride() as usize * r[idx];
                output[pos..pos + n].copy_from_slice(&(r[src] as u64).to_le_bytes()[..n]);
            }
            BitSelect(dst, src, bit, zero, one) => {
                r[dst] = if r[src] & (1 << bit) == 0 { zero } else { one } as usize;
            }
            IfEq(src, value, ref yes, ref no) => execute(
                if r[src] == value { yes } else { no },
                args,
                input,
                output,
                r,
            ),
            RepeatUntil(idx, end, ref body) => loop {
                execute(body, args, input, output, r);
                if r[idx] == r[end] {
                    break;
                }
            },
        }
    }
}

fn template(encoding: Encoding) -> Vec<Op> {
    use Op::*;
    use Width::*;
    match encoding {
        Encoding::RunEnds => {
            let (run, limit, pos, stop, val) = (0, 1, 2, 3, 4);
            vec![
                Set(run, 0),
                Param(limit, Slot::Limit),
                Set(pos, 0),
                RepeatUntil(
                    run,
                    limit,
                    vec![
                        Load(stop, Word, Slot::Zero, run),
                        Load(val, Word, Slot::Data, run),
                        RepeatUntil(
                            pos,
                            stop,
                            vec![Store(Word, Slot::Zero, pos, val), Inc(pos, 1)],
                        ),
                        Inc(run, 1),
                    ],
                ),
            ]
        }
        Encoding::PackedStatus => {
            let (group, limit, pos, bits, val) = (0, 1, 2, 3, 4);
            let mut body = vec![Load(bits, Byte, Slot::Data, group)];
            for bit in 0..8 {
                body.extend([
                    BitSelect(val, bits, bit, b'O', b'F'),
                    Store(Byte, Slot::Zero, pos, val),
                    Inc(pos, 1),
                ]);
            }
            body.push(Inc(group, 1));
            vec![
                Set(group, 0),
                Param(limit, Slot::Limit),
                Set(pos, 0),
                RepeatUntil(group, limit, body),
            ]
        }
        Encoding::Fsst3 => {
            let (row, limit, read, stop, write, byte, symbol, len) = (0, 1, 2, 3, 4, 5, 6, 7);
            vec![
                Set(row, 0),
                Param(limit, Slot::ValidityCount),
                Set(byte, 255),
                RepeatUntil(
                    row,
                    limit,
                    vec![Store(Byte, Slot::Out, row, byte), Inc(row, 1)],
                ),
                Set(row, 0),
                Param(limit, Slot::Limit),
                Set(read, 0),
                Set(write, 0),
                Store(Word, Slot::DestOffsets, row, write),
                RepeatUntil(
                    row,
                    limit,
                    vec![
                        Inc(row, 1),
                        Load(stop, Word, Slot::Offsets, row),
                        RepeatUntil(
                            read,
                            stop,
                            vec![
                                Load(byte, Byte, Slot::Data, read),
                                Inc(read, 1),
                                IfEq(
                                    byte,
                                    255,
                                    vec![
                                        Load(symbol, Byte, Slot::Data, read),
                                        Inc(read, 1),
                                        Store(Byte, Slot::DestData, write, symbol),
                                        Inc(write, 1),
                                    ],
                                    vec![
                                        Load(len, Byte, Slot::Lengths, byte),
                                        Load(symbol, Symbol, Slot::Symbols, byte),
                                        Store(Symbol, Slot::DestData, write, symbol),
                                        Add(write, len),
                                    ],
                                ),
                            ],
                        ),
                        Store(Word, Slot::DestOffsets, row, write),
                    ],
                ),
            ]
        }
    }
}

fn run_ends(input: &[u8], rows: usize) -> Result<(usize, Vec<Args>)> {
    let runs = input.len() / 8;
    if runs == 0 || input.len() != runs * 8 {
        return Err("bad run count");
    }
    let mut prev = 0;
    for i in 0..runs {
        let end = word(input, i * 4)?;
        if end <= prev || end > rows {
            return Err("invalid run end");
        }
        prev = end;
    }
    if prev != rows {
        return Err("incomplete runs");
    }
    Ok((rows * 4, vec![arguments(runs, runs * 4)]))
}
fn packed(input: &[u8], rows: usize) -> Result<(usize, Vec<Args>)> {
    if !rows.is_multiple_of(8) {
        return Err("partial packed group");
    }
    let groups = rows / 8;
    let mut tag = (groups << 1) | 1;
    let mut start = 0;
    loop {
        let expected = (tag & 127) | if tag >= 128 { 128 } else { 0 };
        if input.get(start) != Some(&(expected as u8)) {
            return Err("bad packed run header");
        }
        start += 1;
        tag >>= 7;
        if tag == 0 {
            break;
        }
    }
    if input.len() != start + groups {
        return Err("bad packed run length");
    }
    Ok((rows, vec![arguments(groups, start)]))
}
// A column's output is validity, LE u32 offsets, then 8 bytes of capacity
// per compressed byte. Even the last speculative full symbol store fits.
fn fsst(input: &[u8], rows: usize) -> Result<(usize, Vec<Args>)> {
    if !rows.is_multiple_of(8) || word(input, 0)? != rows || word(input, 4)? != 16 {
        return Err("invalid FSST batch header");
    }
    let mut args = Vec::with_capacity(3);
    let mut out = 0;
    for col in 0..3 {
        let start = word(input, 4 + col * 4)?;
        let end = if col == 2 {
            input.len()
        } else {
            word(input, 8 + col * 4)?
        };
        if start >= end || !start.is_multiple_of(8) || end > input.len() {
            return Err("bad column range");
        }
        let count = input[start] as usize;
        let lengths = start + 1;
        let symbols = (lengths + count).next_multiple_of(8);
        let offsets = symbols + 8 * count;
        let data = offsets + 4 * (rows + 1);
        if data >= end || word(input, offsets)? != 0 {
            return Err("invalid offsets");
        }
        for idx in 0..count {
            let len = input[lengths + idx] as usize;
            let at = symbols + 8 * idx;
            if !(1..=8).contains(&len) || !input[at..at + len].is_ascii() {
                return Err("invalid symbol for ASCII subset");
            }
        }
        let mut cursor = 0;
        for i in 1..=rows {
            let next = word(input, offsets + i * 4)?;
            if next <= cursor || next > end - data {
                return Err("empty or invalid row");
            }
            while cursor < next {
                let b = input[data + cursor];
                cursor += 1;
                if b == 255 {
                    if cursor == next || !input[data + cursor].is_ascii() {
                        return Err("bad escape");
                    }
                    cursor += 1;
                } else if b as usize >= count {
                    return Err("invalid symbol index");
                }
            }
        }
        if (col == 2 && data + cursor != end)
            || (col < 2 && (data + cursor).next_multiple_of(8) != end)
        {
            return Err("unexpected column tail");
        }

        let dest_offsets = out + rows / 8;
        let dest_data = dest_offsets + 4 * (rows + 1);
        let mut column = arguments(rows, data);
        column[Slot::Lengths as usize] = lengths;
        column[Slot::Symbols as usize] = symbols;
        column[Slot::Offsets as usize] = offsets;
        column[Slot::ValidityCount as usize] = rows / 8;
        column[Slot::Out as usize] = out;
        column[Slot::DestOffsets as usize] = dest_offsets;
        column[Slot::DestData as usize] = dest_data;
        args.push(column);
        out = dest_data + cursor * 8;
    }
    Ok((out, args))
}

#[cfg(test)]
mod tests {
    use super::{verify_block, Op::*, REGISTERS};
    #[test]
    fn program_checks_do_not_require_input_bytes() {
        for body in [
            vec![Set(0, 0), Inc(1, 1)],
            vec![Set(0, 0), Set(1, 1), RepeatUntil(0, 1, vec![])],
            vec![
                Set(0, 0),
                Set(1, 1),
                RepeatUntil(0, 1, vec![Inc(0, 1), Inc(1, 1)]),
            ],
            vec![Set(0, 0), IfEq(0, 0, vec![Set(1, 2)], vec![]), Add(0, 1)],
            vec![Set(REGISTERS, 1)],
        ] {
            assert!(verify_block(&body, &mut [false; REGISTERS]).is_err());
        }
    }
}
