pub mod case;
pub mod oracle;
pub mod plan;
pub mod seeds;

use arbitrary::{Arbitrary, Unstructured};
use serde::{de::DeserializeOwned, Serialize};

pub fn decode<T>(bytes: &[u8]) -> Option<T>
where
    T: for<'a> Arbitrary<'a> + DeserializeOwned,
{
    if bytes.iter().find(|byte| !byte.is_ascii_whitespace()) == Some(&b'{') {
        if let Ok(case) = serde_json::from_slice(bytes) {
            return Some(case);
        }
    }
    T::arbitrary(&mut Unstructured::new(bytes)).ok()
}

pub fn dump<T: Serialize>(case: &T) -> String {
    serde_json::to_string_pretty(case).expect("fuzz cases always serialize")
}
