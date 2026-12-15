//! Independent handwritten Rust reference. Read the serialized headers
//! directly so this path does not depend on a Loom plan.
use loom_ffi::interp::physical::Encoding;

pub fn word(bytes: &[u8], pos: usize) -> usize {
    u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize
}

pub fn decode(kind: Encoding, input: &[u8], rows: usize, out: &mut [u8]) {
    match kind {
        Encoding::RunEnds => {
            let (ends, values) = input.split_at(input.len() / 2);
            let mut start = 0;
            let dst = out.as_chunks_mut::<4>().0;
            for (stop, value) in ends
                .as_chunks::<4>()
                .0
                .iter()
                .zip(values.as_chunks::<4>().0)
            {
                let end = u32::from_le_bytes(*stop) as usize;
                dst[start..end].fill(*value);
                start = end;
            }
        }
        Encoding::PackedStatus => {
            let start = input.iter().position(|v| v & 128 == 0).unwrap() + 1;
            for (&byte, chunk) in input[start..].iter().zip(out.chunks_exact_mut(8)) {
                for (i, dst) in chunk.iter_mut().enumerate() {
                    *dst = if byte & (1 << i) == 0 { b'O' } else { b'F' };
                }
            }
        }
        Encoding::Fsst3 => {
            let mut base = 0;
            for i in 1..=3 {
                let col = word(input, 4 * i);
                let count = input[col] as usize;
                let lengths = &input[col + 1..col + 1 + count];
                let symbols = (col + 1 + count).next_multiple_of(8);
                let offsets = symbols + 8 * count;
                let data = offsets + (rows + 1) * 4;
                out[base..base + rows / 8].fill(255);
                let dest = base + rows / 8;
                let payload = dest + (rows + 1) * 4;
                out[dest..dest + 4].fill(0);
                let (mut read, mut write) = (0, 0);
                for row in 1..=rows {
                    let stop = word(input, offsets + row * 4);
                    while read < stop {
                        let b = input[data + read] as usize;
                        read += 1;
                        let at = payload + write;
                        if b == 255 {
                            out[at] = input[data + read];
                            read += 1;
                            write += 1;
                        } else {
                            let p = symbols + b * 8;
                            out[at..at + 8].copy_from_slice(&input[p..p + 8]);
                            write += lengths[b] as usize;
                        }
                    }
                    let p = dest + row * 4;
                    out[p..p + 4].copy_from_slice(&(write as u32).to_le_bytes());
                }
                base = payload + read * 8;
            }
        }
    }
}
