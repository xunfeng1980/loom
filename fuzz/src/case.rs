use arbitrary::{Arbitrary, Result, Unstructured};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Arbitrary)]
pub struct Case {
    pub plan: PlanCase,
    #[serde(default)]
    pub budgets: BudgetCase,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Arbitrary)]
pub enum PlanCase {
    Values(ValuesCase),
    Fold(FoldCase),
    Delta(DeltaCase),
    Fixed(FixedCase),
    Variable(VariableCase),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ValuesCase {
    pub expr: ValuesExpr,
    pub rows: Vec<ValueRow>,
    pub scale: i32,
    pub threshold: i32,
}

impl<'a> Arbitrary<'a> for ValuesCase {
    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        Ok(Self {
            expr: u.arbitrary()?,
            rows: bounded_vec(u, 8, true)?,
            scale: u.arbitrary()?,
            threshold: u.arbitrary()?,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Arbitrary)]
pub enum ValuesExpr {
    Project,
    FilterProject,
    Case,
    ShortCircuit,
    GlobalAggregate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Arbitrary)]
pub struct ValueRow {
    pub x: Option<i32>,
    pub b: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FoldCase {
    pub values: Vec<i32>,
    pub mutation: InputMutation,
}

impl<'a> Arbitrary<'a> for FoldCase {
    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        Ok(Self {
            values: bounded_vec(u, 16, false)?,
            mutation: u.arbitrary()?,
        })
    }
}

impl FoldCase {
    pub fn input(&self) -> Vec<u8> {
        let mut bytes: Vec<_> = self.values.iter().flat_map(|v| v.to_le_bytes()).collect();
        self.mutation.apply(&mut bytes);
        bytes
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeltaCase {
    pub initial: i32,
    pub deltas: Vec<i8>,
    pub mutation: InputMutation,
}

impl<'a> Arbitrary<'a> for DeltaCase {
    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        Ok(Self {
            initial: u.arbitrary()?,
            deltas: bounded_vec(u, 24, false)?,
            mutation: u.arbitrary()?,
        })
    }
}

impl DeltaCase {
    pub fn input(&self) -> Vec<u8> {
        let mut bytes = self.initial.to_le_bytes().to_vec();
        bytes.extend(self.deltas.iter().map(|v| *v as u8));
        self.mutation.apply(&mut bytes);
        bytes
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FixedCase {
    pub shape: FixedShape,
    pub query: RecordQuery,
    pub rows: Vec<FixedRow>,
    pub mutation: InputMutation,
}

impl<'a> Arbitrary<'a> for FixedCase {
    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        Ok(Self {
            shape: u.arbitrary()?,
            query: u.arbitrary()?,
            rows: bounded_vec(u, 8, false)?,
            mutation: u.arbitrary()?,
        })
    }
}

impl FixedCase {
    pub fn simple(rows: Vec<FixedRow>, mutation: InputMutation) -> Self {
        Self {
            shape: FixedShape::Sensor,
            query: RecordQuery::GlobalAggregate,
            rows,
            mutation,
        }
    }

    pub fn input(&self) -> Vec<u8> {
        let stride = match self.shape {
            FixedShape::Sensor => 16,
            FixedShape::AllWidths => 34,
        };
        let mut bytes = Vec::with_capacity(stride * self.rows.len());
        for row in &self.rows {
            bytes.extend(&row.bytes[..stride]);
        }
        if let Some(row) = self.rows.last() {
            let base = (self.rows.len() - 1) * stride;
            match self.mutation {
                InputMutation::InvalidValue if self.shape == FixedShape::Sensor => {
                    bytes[base + 12..base + 14].copy_from_slice(&151_i16.to_le_bytes());
                }
                InputMutation::InvalidValue | InputMutation::UnsignedHighBit
                    if self.shape == FixedShape::AllWidths =>
                {
                    bytes[base + 26] = 128;
                }
                _ => {}
            }
            let _ = row;
        }
        self.mutation.apply(&mut bytes);
        bytes
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StreamFixedCase {
    pub rows: Vec<FixedRow>,
    pub mutation: InputMutation,
}

impl<'a> Arbitrary<'a> for StreamFixedCase {
    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        Ok(Self {
            rows: bounded_vec(u, 8, false)?,
            mutation: u.arbitrary()?,
        })
    }
}

impl StreamFixedCase {
    pub fn input(&self) -> Vec<u8> {
        FixedCase::simple(self.rows.clone(), self.mutation).input()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Arbitrary)]
pub enum FixedShape {
    Sensor,
    AllWidths,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Arbitrary)]
pub enum RecordQuery {
    Scan,
    FilterProject,
    GlobalAggregate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Arbitrary)]
pub struct FixedRow {
    pub bytes: [u8; 34],
}

impl Serialize for FixedRow {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        self.bytes.as_slice().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for FixedRow {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let bytes = Vec::<u8>::deserialize(deserializer)?;
        let bytes = bytes.try_into().map_err(|v: Vec<u8>| {
            serde::de::Error::custom(format!("expected 34 row bytes, got {}", v.len()))
        })?;
        Ok(Self { bytes })
    }
}

impl FixedRow {
    pub fn sensor(timestamp: i64, device: u32, temperature: i16, humidity: u16) -> Self {
        let mut row = Self { bytes: [0; 34] };
        row.bytes[0..8].copy_from_slice(&timestamp.to_le_bytes());
        row.bytes[8..12].copy_from_slice(&device.to_be_bytes());
        row.bytes[12..14].copy_from_slice(&temperature.to_le_bytes());
        row.bytes[14..16].copy_from_slice(&humidity.to_be_bytes());
        row
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StreamVariableCase {
    pub signed_length: bool,
    pub rows: Vec<VariableRow>,
    pub mutation: InputMutation,
}

impl<'a> Arbitrary<'a> for StreamVariableCase {
    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        Ok(Self {
            signed_length: u.arbitrary()?,
            rows: bounded_vec(u, 8, false)?,
            mutation: u.arbitrary()?,
        })
    }
}

impl StreamVariableCase {
    pub fn input(&self) -> Vec<u8> {
        VariableCase {
            query: RecordQuery::GlobalAggregate,
            signed_length: self.signed_length,
            rows: self.rows.clone(),
            mutation: self.mutation,
        }
        .input()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VariableCase {
    pub query: RecordQuery,
    pub signed_length: bool,
    pub rows: Vec<VariableRow>,
    pub mutation: InputMutation,
}

impl<'a> Arbitrary<'a> for VariableCase {
    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        Ok(Self {
            query: u.arbitrary()?,
            signed_length: u.arbitrary()?,
            rows: bounded_vec(u, 8, false)?,
            mutation: u.arbitrary()?,
        })
    }
}

impl VariableCase {
    pub fn input(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        for (index, row) in self.rows.iter().enumerate() {
            let mut temperature = row.temperature.rem_euclid(251) - 100;
            let mut humidity = row.humidity % 101;
            if index + 1 == self.rows.len() && self.mutation == InputMutation::InvalidValue {
                humidity = 101;
            }
            if index + 1 == self.rows.len() && self.mutation == InputMutation::UnsignedHighBit {
                temperature = 151;
            }
            bytes.extend(temperature.to_le_bytes());
            let length = if index + 1 == self.rows.len()
                && self.mutation == InputMutation::UnsignedHighBit
            {
                LengthCase::HighUnsigned
            } else {
                row.length
            };
            let payload_len = row.payload.len();
            if self.signed_length {
                let n = match length {
                    LengthCase::Exact => payload_len as i64,
                    LengthCase::Zero => 0,
                    LengthCase::OneBeyond => payload_len as i64 + 1,
                    LengthCase::NegativeOne => -1,
                    LengthCase::Min => i64::MIN,
                    LengthCase::Max | LengthCase::HighUnsigned => i64::MAX,
                };
                bytes.extend(n.to_be_bytes());
            } else {
                let n = match length {
                    LengthCase::Exact => payload_len as u8,
                    LengthCase::Zero => 0,
                    LengthCase::OneBeyond => payload_len as u8 + 1,
                    LengthCase::NegativeOne | LengthCase::Min | LengthCase::Max => 255,
                    LengthCase::HighUnsigned => u8::MAX,
                };
                bytes.push(n);
            }
            bytes.extend(&row.payload);
            bytes.extend(humidity.to_be_bytes());
        }
        self.mutation.apply(&mut bytes);
        bytes
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VariableRow {
    pub temperature: i16,
    pub length: LengthCase,
    pub payload: Vec<u8>,
    pub humidity: u16,
}

impl<'a> Arbitrary<'a> for VariableRow {
    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        Ok(Self {
            temperature: u.arbitrary()?,
            length: u.arbitrary()?,
            payload: bounded_vec(u, 8, false)?,
            humidity: u.arbitrary()?,
        })
    }
}

impl VariableRow {
    pub fn new(temperature: i16, length: LengthCase, payload: &[u8], humidity: u16) -> Self {
        Self {
            temperature,
            length,
            payload: payload.to_vec(),
            humidity,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Arbitrary)]
pub enum LengthCase {
    Exact,
    Zero,
    OneBeyond,
    NegativeOne,
    Min,
    Max,
    HighUnsigned,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, Arbitrary)]
pub enum InputMutation {
    #[default]
    None,
    Truncate(u16),
    Append(u8),
    Flip {
        index: u16,
        mask: u8,
    },
    InvalidValue,
    UnsignedHighBit,
}

impl InputMutation {
    fn apply(self, bytes: &mut Vec<u8>) {
        match self {
            Self::Truncate(at) => {
                let at = usize::from(at);
                bytes.truncate(at.min(bytes.len()));
            }
            Self::Append(byte) => bytes.push(byte),
            Self::Flip { index, mask } if !bytes.is_empty() => {
                let index = usize::from(index) % bytes.len();
                bytes[index] ^= mask;
            }
            _ => {}
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, Arbitrary)]
pub struct BudgetCase {
    #[serde(default)]
    pub steps: Threshold,
    #[serde(default)]
    pub cells: Threshold,
    #[serde(default)]
    pub bytes: Threshold,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, Arbitrary)]
pub enum Threshold {
    #[default]
    Default,
    Around {
        base: u32,
        offset: Offset,
    },
}

impl Threshold {
    pub fn at(base: u32, offset: Offset) -> Self {
        Self::Around { base, offset }
    }

    pub fn resolve(self, default: usize) -> usize {
        match self {
            Self::Default => default,
            Self::Around { base, offset } => {
                let base = base as usize;
                match offset {
                    Offset::MinusOne => base.saturating_sub(1),
                    Offset::Exact => base,
                    Offset::PlusOne => base.saturating_add(1),
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, Arbitrary)]
pub enum Offset {
    MinusOne,
    #[default]
    Exact,
    PlusOne,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StreamCase {
    pub plan: StreamPlan,
    pub query: StreamQuery,
    #[serde(default)]
    pub budgets: StreamBudgetCase,
    #[serde(default)]
    pub shape: StreamShape,
}

impl<'a> Arbitrary<'a> for StreamCase {
    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        Ok(Self {
            plan: u.arbitrary()?,
            query: u.arbitrary()?,
            budgets: u.arbitrary()?,
            shape: StreamShape {
                chunk_bytes: u.arbitrary()?,
                partitions: bounded_vec(u, 32, false)?,
                empty_tail: u.arbitrary()?,
            },
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Arbitrary)]
pub enum StreamPlan {
    Fixed(StreamFixedCase),
    Variable(StreamVariableCase),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Arbitrary)]
pub enum StreamQuery {
    CountAvg,
    Extremes,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, Arbitrary)]
pub struct StreamBudgetCase {
    #[serde(flatten)]
    pub sql: BudgetCase,
    #[serde(default)]
    pub record_bytes: Threshold,
    #[serde(default)]
    pub input_bytes: Threshold,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, Arbitrary)]
pub struct StreamShape {
    pub chunk_bytes: u16,
    pub partitions: Vec<u16>,
    pub empty_tail: u8,
}

impl StreamShape {
    pub fn internal_chunk_bytes(&self) -> usize {
        match self.chunk_bytes {
            0 => 1,
            1 => 3,
            2 => 65_533,
            3 => 65_536,
            value => usize::from(value % 255) + 1,
        }
    }

    pub fn partitions<'a>(&self, input: &'a [u8]) -> Vec<&'a [u8]> {
        let mut result = Vec::new();
        let mut position: usize = 0;
        for &requested in &self.partitions {
            let end = position
                .saturating_add(usize::from(requested))
                .min(input.len());
            result.push(&input[position..end]);
            position = end;
        }
        result.push(&input[position..]);
        for _ in 0..self.empty_tail % 4 {
            result.push(&[]);
        }
        result
    }
}

fn bounded_vec<'a, T>(u: &mut Unstructured<'a>, max: usize, nonempty: bool) -> Result<Vec<T>>
where
    T: Arbitrary<'a>,
{
    let min = usize::from(nonempty);
    let len = min + usize::from(u8::arbitrary(u)?) % (max - min + 1);
    (0..len).map(|_| u.arbitrary()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partitions_preserve_input_and_include_empty_chunks() {
        let shape = StreamShape {
            chunk_bytes: 0,
            partitions: vec![2, 0, 20, 1],
            empty_tail: 2,
        };
        let parts = shape.partitions(&[1, 2, 3]);
        assert_eq!(
            parts,
            vec![
                &[1, 2][..],
                &[][..],
                &[3][..],
                &[][..],
                &[][..],
                &[][..],
                &[][..]
            ]
        );
        assert_eq!(parts.concat(), [1, 2, 3]);
        assert_eq!(shape.internal_chunk_bytes(), 1);
    }

    #[test]
    fn required_internal_chunk_sizes_are_reachable() {
        let sizes: Vec<_> = (0..4)
            .map(|chunk_bytes| StreamShape {
                chunk_bytes,
                ..StreamShape::default()
            })
            .map(|shape| shape.internal_chunk_bytes())
            .collect();
        assert_eq!(sizes, [1, 3, 65_533, 65_536]);
    }

    #[test]
    fn thresholds_cover_t_minus_one_t_and_t_plus_one() {
        assert_eq!(Threshold::at(10, Offset::MinusOne).resolve(100), 9);
        assert_eq!(Threshold::at(10, Offset::Exact).resolve(100), 10);
        assert_eq!(Threshold::at(10, Offset::PlusOne).resolve(100), 11);
    }
}
