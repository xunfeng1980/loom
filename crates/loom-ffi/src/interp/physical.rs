//! Experimental physical kernels for the AnyBlox benchmark. The only way to
//! obtain a program is to validate an immutable input and instantiate a closed
//! template. These instructions are internal and have no wire representation.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
    Set(Reg, usize),
    Inc(Reg, usize),
    Add(Reg, Reg),
    Load(Reg, Width, usize, Reg),
    Store(Width, usize, Reg, Reg),
    BitSelect(Reg, Reg, usize, u8, u8),
    IfEq(Reg, usize, Vec<Op>, Vec<Op>),
    RepeatUntil(Reg, Reg, Vec<Op>),
}

pub struct Program<'a> {
    input: &'a [u8],
    output_len: usize,
    code: Vec<Op>,
}

type Result<T> = std::result::Result<T, &'static str>;

fn word(input: &[u8], pos: usize) -> Result<usize> {
    let bytes = input.get(pos..pos + 4).ok_or("truncated word")?;
    Ok(u32::from_le_bytes(bytes.try_into().unwrap()) as usize)
}

impl<'a> Program<'a> {
    pub fn prepare(encoding: Encoding, input: &'a [u8], rows: usize) -> Result<Self> {
        if usize::BITS < 64 || rows == 0 || rows > 4_194_304 || input.len() > 64 * 1024 * 1024 {
            return Err("batch outside physical kernel limits");
        }
        let (output_len, code) = match encoding {
            Encoding::RunEnds => run_ends(input, rows)?,
            Encoding::PackedStatus => packed(input, rows)?,
            Encoding::Fsst3 => fsst(input, rows)?,
        };
        Ok(Self {
            input,
            output_len,
            code,
        })
    }

    pub fn output_len(&self) -> usize {
        self.output_len
    }

    #[cfg(feature = "jit")]
    pub(crate) fn instructions(&self) -> &[Op] {
        &self.code
    }

    #[cfg(feature = "jit")]
    pub(crate) fn input(&self) -> &'a [u8] {
        self.input
    }

    pub fn interpret(&self, output: &mut [u8]) -> Result<()> {
        if output.len() < self.output_len {
            return Err("short output");
        }
        execute(&self.code, self.input, output, &mut [0; REGISTERS]);
        Ok(())
    }
}

fn execute(code: &[Op], input: &[u8], output: &mut [u8], r: &mut [usize; REGISTERS]) {
    use Op::*;
    for op in code {
        match *op {
            Set(dst, value) => r[dst] = value,
            Inc(dst, value) => r[dst] += value,
            Add(dst, src) => r[dst] += r[src],
            Load(dst, width, base, idx) => {
                let n = width as usize;
                let pos = base + n * r[idx];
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
                let pos = base + width.output_stride() as usize * r[idx];
                output[pos..pos + n].copy_from_slice(&(r[src] as u64).to_le_bytes()[..n]);
            }
            BitSelect(dst, src, bit, zero, one) => {
                r[dst] = if r[src] & (1 << bit) == 0 { zero } else { one } as usize;
            }
            IfEq(src, value, ref yes, ref no) => {
                execute(if r[src] == value { yes } else { no }, input, output, r)
            }
            RepeatUntil(idx, end, ref body) => loop {
                execute(body, input, output, r);
                if r[idx] == r[end] {
                    break;
                }
            },
        }
    }
}

fn run_ends(input: &[u8], rows: usize) -> Result<(usize, Vec<Op>)> {
    use Op::*;
    use Width::Word;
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
    let (run, limit, pos, stop, val) = (0, 1, 2, 3, 4);
    Ok((
        rows * 4,
        vec![
            Set(run, 0),
            Set(limit, runs),
            Set(pos, 0),
            RepeatUntil(
                run,
                limit,
                vec![
                    Load(stop, Word, 0, run),
                    Load(val, Word, runs * 4, run),
                    RepeatUntil(pos, stop, vec![Store(Word, 0, pos, val), Inc(pos, 1)]),
                    Inc(run, 1),
                ],
            ),
        ],
    ))
}

fn packed(input: &[u8], rows: usize) -> Result<(usize, Vec<Op>)> {
    use Op::*;
    use Width::Byte;
    if rows % 8 != 0 {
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
    let (group, limit, pos, bits, val) = (0, 1, 2, 3, 4);
    let mut body = vec![Load(bits, Byte, start, group)];
    for bit in 0..8 {
        body.extend([
            BitSelect(val, bits, bit, b'O', b'F'),
            Store(Byte, 0, pos, val),
            Inc(pos, 1),
        ]);
    }
    body.push(Inc(group, 1));
    Ok((
        rows,
        vec![
            Set(group, 0),
            Set(limit, groups),
            Set(pos, 0),
            RepeatUntil(group, limit, body),
        ],
    ))
}

// A column's output is validity, LE u32 offsets, then 8 bytes of capacity
// per compressed byte. Even the last speculative full symbol store fits.
fn fsst(input: &[u8], rows: usize) -> Result<(usize, Vec<Op>)> {
    use Op::*;
    use Width::*;
    if rows % 8 != 0 || word(input, 0)? != rows || word(input, 4)? != 16 {
        return Err("invalid FSST batch header");
    }
    let mut code = Vec::new();
    let mut out = 0;
    for col in 0..3 {
        let start = word(input, 4 + col * 4)?;
        let end = if col == 2 {
            input.len()
        } else {
            word(input, 8 + col * 4)?
        };
        if start >= end || start % 8 != 0 || end > input.len() {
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
        let (row, limit, read, stop, write, byte, symbol, len) = (0, 1, 2, 3, 4, 5, 6, 7);
        let dest_offsets = out + rows / 8;
        let dest_data = dest_offsets + 4 * (rows + 1);
        code.extend([
            Set(row, 0),
            Set(limit, rows / 8),
            Set(byte, 255),
            RepeatUntil(row, limit, vec![Store(Byte, out, row, byte), Inc(row, 1)]),
            Set(row, 0),
            Set(limit, rows),
            Set(read, 0),
            Set(write, 0),
            Store(Word, dest_offsets, row, write),
            RepeatUntil(
                row,
                limit,
                vec![
                    Inc(row, 1),
                    Load(stop, Word, offsets, row),
                    RepeatUntil(
                        read,
                        stop,
                        vec![
                            Load(byte, Byte, data, read),
                            Inc(read, 1),
                            IfEq(
                                byte,
                                255,
                                vec![
                                    Load(symbol, Byte, data, read),
                                    Inc(read, 1),
                                    Store(Byte, dest_data, write, symbol),
                                    Inc(write, 1),
                                ],
                                vec![
                                    Load(len, Byte, lengths, byte),
                                    Load(symbol, Symbol, symbols, byte),
                                    Store(Symbol, dest_data, write, symbol),
                                    Add(write, len),
                                ],
                            ),
                        ],
                    ),
                    Store(Word, dest_offsets, row, write),
                ],
            ),
        ]);
        out = dest_data + cursor * 8;
    }
    Ok((out, code))
}
