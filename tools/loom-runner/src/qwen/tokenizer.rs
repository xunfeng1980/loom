//! Byte-level BPE for the pinned tokenizer, matching the SQL demo's text subset.
use regex::Regex;
use serde_json::Value;
use std::collections::HashMap;
use unicode_normalization::UnicodeNormalization;

pub struct Tokenizer {
    bytes: [usize; 256],
    pieces: Vec<Vec<u8>>,
    merges: HashMap<(usize, usize), (usize, usize)>,
}

impl Tokenizer {
    // The caller has already verified the exact tokenizer digest.
    pub fn load(data: &[u8]) -> Result<Self, String> {
        let t: Value = serde_json::from_slice(data).map_err(|e| e.to_string())?;
        let vocab = t["model"]["vocab"]
            .as_object()
            .ok_or("missing vocabulary")?;
        let mut alphabet = [0u8; 512];
        let mut extra = 256;
        for b in 0..=255u8 {
            let c = if matches!(b,33..=126|161..=172|174..=255) {
                b as usize
            } else {
                extra += 1;
                extra - 1
            };
            alphabet[c] = b;
        }
        let mut pieces = vec![Vec::new(); 248320];
        let mut bytes = [0; 256];
        for (word, value) in vocab {
            let id = value.as_u64().ok_or("invalid token")? as usize;
            let piece: Vec<u8> = word.chars().map(|ch| alphabet[ch as usize]).collect();
            if let [b] = piece.as_slice() {
                bytes[*b as usize] = id;
            }
            pieces[id] = piece;
        }
        for token in t["added_tokens"]
            .as_array()
            .ok_or("missing special tokens")?
        {
            let id = token["id"].as_u64().ok_or("invalid special token")? as usize;
            pieces[id] = token["content"]
                .as_str()
                .ok_or("missing token text")?
                .as_bytes()
                .to_vec();
        }
        let get = |word: &str| {
            vocab
                .get(word)
                .and_then(Value::as_u64)
                .map(|v| v as usize)
                .ok_or("invalid BPE rule")
        };
        let mut merges = HashMap::new();
        for (rank, pair) in t["model"]["merges"]
            .as_array()
            .ok_or("missing merges")?
            .iter()
            .enumerate()
        {
            let (a, b) = pair
                .as_str()
                .and_then(|s| s.split_once(' '))
                .ok_or("invalid BPE pair")?;
            merges.insert((get(a)?, get(b)?), (rank, get(&format!("{a}{b}"))?));
        }
        Ok(Self {
            bytes,
            pieces,
            merges,
        })
    }

    pub fn encode(&self, text: &str, chat: bool) -> Result<Vec<usize>, String> {
        let text: String = text.nfc().collect();
        if text.split_whitespace().next().is_none()
            || text
                .chars()
                .zip(text.chars().skip(1))
                .any(|(a, b)| a.is_whitespace() && b.is_whitespace())
        {
            return Err("expected text without consecutive whitespace".into());
        }
        let pattern=Regex::new(r"(?i:'s|'t|'re|'ve|'m|'ll|'d)|[^\r\n\p{L}\p{N}]?[\p{L}\p{M}]+|\p{N}| ?[^\s\p{L}\p{M}\p{N}]+[\r\n]*|\s*[\r\n]+|\s+").map_err(|e|e.to_string())?;
        let mut ids = Vec::new();
        if chat {
            ids.extend([248045, 846, 198]);
        }
        for word in pattern.find_iter(&text) {
            let mut segment: Vec<_> = word
                .as_str()
                .bytes()
                .map(|b| self.bytes[b as usize])
                .collect();
            while let Some((_, i, id)) = segment
                .windows(2)
                .enumerate()
                .filter_map(|(i, pair)| {
                    self.merges
                        .get(&(pair[0], pair[1]))
                        .map(|&(rank, id)| (rank, i, id))
                })
                .min()
            {
                segment[i] = id;
                segment.remove(i + 1);
            }
            ids.extend(segment);
        }
        if chat {
            ids.extend([248046, 198, 248045, 74455, 198, 248068, 271, 248069, 271]);
        }
        Ok(ids)
    }

    pub fn decode(&self, steps: &[(usize, f64)]) -> Result<(String, bool), String> {
        let mut bytes = Vec::new();
        for &(id, _) in steps {
            if matches!(id, 248044 | 248046) {
                break;
            }
            let piece = self
                .pieces
                .get(id)
                .filter(|x| !x.is_empty())
                .ok_or("unmapped output token")?;
            bytes.extend_from_slice(piece);
        }
        let text = String::from_utf8_lossy(&bytes);
        Ok((text.to_string(), matches!(text, std::borrow::Cow::Owned(_))))
    }
}
