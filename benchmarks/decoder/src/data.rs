//! Make the truth buffers from the original values before running any decoder.
use fsst::Compressor;
use loom_ffi::interp::physical::Encoding;

pub struct Buffer {
    pub start: usize,
    pub bytes: Vec<u8>,
}

pub struct Case {
    pub name: &'static str,
    pub encoding: Encoding,
    pub module: &'static str,
    pub rows: usize,
    pub input: Vec<u8>,
    pub columns: Vec<Vec<Buffer>>,
}

impl Case {
    pub fn decoded_bytes(&self) -> usize {
        self.columns.iter().flatten().map(|b| b.bytes.len()).sum()
    }
}

struct Random(u32);
impl Random {
    fn next(&mut self) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        self.0 as usize
    }
}

pub fn runs(rows: usize) -> Case {
    let mut rng = Random(0xdacada);
    let (mut input, mut values, mut bytes) = (Vec::new(), Vec::new(), Vec::new());
    let mut pos = 0;
    while pos < rows {
        // Match the approximate mean length in §5.5.1 (141M rows / 27M runs).
        let mut end = pos + 1;
        while end < rows && rng.next() % 141 >= 27 {
            end += 1;
        }
        let value = (rng.next() as i32).to_le_bytes();
        input.extend((end as u32).to_le_bytes());
        values.extend(value);
        for _ in pos..end {
            bytes.extend(value);
        }
        pos = end;
    }
    input.extend(values);
    Case {
        name: "RLE",
        encoding: Encoding::RunEnds,
        module: "rle",
        rows,
        input,
        columns: vec![vec![Buffer { start: 0, bytes }]],
    }
}

pub fn packed(rows: usize) -> Case {
    let mut rng = Random(0xcafe1234);
    let mut tag = (rows / 8) * 2 + 1;
    let mut input = Vec::new();
    while tag >= 128 {
        input.push((tag as u8) | 128);
        tag >>= 7;
    }
    input.push(tag as u8);
    let bytes: Vec<_> = (0..rows)
        .map(|_| if rng.next() & 1 == 0 { b'O' } else { b'F' })
        .collect();
    for chunk in bytes.chunks_exact(8) {
        input.push(
            chunk
                .iter()
                .enumerate()
                .fold(0, |bits, (i, b)| bits | (u8::from(*b == b'F') << i)),
        );
    }
    Case {
        name: "Bitpacking",
        encoding: Encoding::PackedStatus,
        module: "rle_linestatus_paged",
        rows,
        input,
        columns: vec![vec![Buffer { start: 0, bytes }]],
    }
}

pub fn strings(rows: usize) -> Case {
    let mut rng = Random(0x1892abcd);
    let mut input = vec![0; 16];
    input[..4].copy_from_slice(&(rows as u32).to_le_bytes());
    let mut columns = Vec::new();
    let mut out = 0;
    for (col, vocabulary) in [
        "Alice Andrew Beatrice Carol Caroline Daniel David Eleanor Elizabeth Ethan Francis George Hannah Heidi Ivan Jessica John Joseph Katherine Laura Lily Michael Noah Nora Oliver Patricia Peter Robert Sarah Thomas Vera William",
        "Anderson Bennett Brown Campbell Carter Chen Davis Edwards Fisher Garcia Green Harris Jackson Johnson Jones Kelly King Lee Lewis Martin Miller Moore Nelson Parker Patel Roberts Smith Taylor Thomas Walker White Wilson",
        "AL AK AZ CA CO CT DE FL GA HI IA ID IL IN KS KY LA MA MD ME MI MN MO MS MT NC ND NE NH NJ NM NV NY OH OK OR PA RI SC SD TN TX UT VA VT WA WI WV WY",
    ].iter().enumerate() {
        let words: Vec<_> = vocabulary.split_whitespace().map(str::as_bytes).collect();
        let training = words.iter().copied().cycle().take(2048).collect();
        let compressor = Compressor::train(&training);
        input.resize(input.len().next_multiple_of(8), 0);
        let start = input.len() as u32;
        input[4+col*4..8+col*4].copy_from_slice(&start.to_le_bytes());
        input.push(compressor.symbol_table().len().try_into().unwrap());
        input.extend(compressor.symbol_lengths());
        input.resize(input.len().next_multiple_of(8), 0);
        for sym in compressor.symbol_table() { input.extend(sym.to_u64().to_le_bytes()); }
        let mut offsets = vec![0;4];
        input.extend([0;4]);
        let (mut plain, mut codes) = (Vec::new(), Vec::new());
        for i in 0..rows {
            let from = plain.len();
            plain.extend(words[rng.next() % words.len()]);
            if col < 2 && i % 17 == 0 {
                // Force a literal outside the training alphabet.
                plain.push(b'-');
                plain.extend(words[rng.next() % words.len()]);
            }
            offsets.extend((plain.len() as u32).to_le_bytes());
            codes.extend(compressor.compress(&plain[from..]));
            input.extend((codes.len() as u32).to_le_bytes());
        }
        let mut buffers = Vec::new();
        for bytes in [vec![255;rows/8], offsets, plain] {
            let start = out;
            out += bytes.len();
            buffers.push(Buffer {start, bytes});
        }
        out = buffers[2].start + 8 * codes.len();
        input.extend(codes);
        columns.push(buffers);
    }
    Case {
        name: "FSST",
        encoding: Encoding::Fsst3,
        module: "taxpayer_fsst",
        rows,
        input,
        columns,
    }
}
