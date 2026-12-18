//! Single-root Substrait 0.110.0 extension tables for fixed-width ranges
//! and bounded integer stream programs.
use loom_ir_core::indexed::{Field, Group, Kind, Plan as Ranges, Span, MAX_VECTOR_BYTES};
pub use loom_ir_core::substrait::plan::{duckdb, ValidatedPlan};
use loom_ir_core::substrait::{detail, envelope, read_table};
use prost::Message;
use prost_types::Any;
use substrait_prost::{r#type as ty, Plan, Type};
mod wire {
    include!(concat!(env!("OUT_DIR"), "/loom.scan.v1.rs"));
}
use wire::{fixed_width_scan::Column, FixedWidthScan};
pub mod program;
pub mod record;

pub const MAX_BYTES: usize = 64 * 1024;
const TYPE_URL: &str = "type.googleapis.com/loom.scan.v1.FixedWidthScan";
fn validate(ranges: &Ranges, file_size: u64) -> Result<u64, String> {
    let rows = ranges.validate(&[file_size])?;
    if ranges.version.is_some()
        || ranges.groups.len() != 1
        || ranges.fields.iter().any(|f| {
            f.nullable
                || f.width()
                    .is_none_or(|w| w * rows.min(2048) > MAX_VECTOR_BYTES)
        })
    {
        return Err("expected one non-null fixed-width group within the vector budget".into());
    }
    Ok(rows)
}

pub fn encode(ranges: &Ranges, file_size: u64, hash: blake3::Hash) -> Result<Vec<u8>, String> {
    let rows = validate(ranges, file_size)?;
    let mut columns = Vec::new();
    for (field, spans) in ranges.fields.iter().zip(&ranges.groups[0].columns) {
        let byte_offset = match spans.as_slice() {
            [] if rows == 0 => 0,
            [Span(Some(start), _, _, None)] => *start,
            _ => return Err("expected contiguous fixed-width data".into()),
        };
        columns.push(Column {
            byte_offset,
            dimension: field.dimension,
        });
    }
    let scan = FixedWidthScan {
        file_size,
        file_blake3: hash.as_bytes().to_vec(),
        rows,
        columns,
    };
    let plan = envelope(
        &ranges.fields,
        scan.encode_to_vec(),
        "loom".into(),
        TYPE_URL,
    );
    if plan.encoded_len() > MAX_BYTES {
        return Err("Substrait plan exceeds 64 KiB".into());
    }
    Ok(plan.encode_to_vec())
}

pub struct Projection {
    pub ranges: Ranges,
    pub file_size: u64,
    pub hash: blake3::Hash,
    pub rows: u64,
}

fn scalar(ty: &Type) -> Option<Kind> {
    use ty::Kind as T;
    let kind = match ty.kind.as_ref()? {
        T::List(list) => list.r#type.as_ref()?.kind.as_ref()?,
        other => other,
    };
    match kind {
        T::Fp32(_) => Some(Kind::F32),
        T::Fp64(_) => Some(Kind::F64),
        T::I32(_) => Some(Kind::I32),
        T::I64(_) => Some(Kind::I64),
        _ => None,
    }
}

fn parse(bytes: &[u8]) -> Result<Plan, String> {
    if bytes.is_empty() || bytes.len() > MAX_BYTES {
        return Err("invalid Substrait plan size".into());
    }
    let plan = Plan::decode(bytes).map_err(|e| e.to_string())?;
    if plan.encoded_len() != bytes.len() {
        return Err("noncanonical or unknown protobuf fields".into());
    }
    Ok(plan)
}

// Rebuild the complete profile so filters, projections, variations and
// semantic extensions cannot be silently discarded by either reader.
fn check_envelope(plan: &Plan, fields: &[Field], detail: &Any) -> Result<(), String> {
    let producer = plan
        .version
        .as_ref()
        .ok_or("missing version")?
        .producer
        .clone();
    let mut expected = envelope(fields, detail.value.clone(), producer, &detail.type_url);
    if plan.expected_type_urls.is_empty() {
        expected.expected_type_urls.clear();
    }
    if *plan != expected {
        return Err("unsupported Substrait feature or inconsistent schema".into());
    }
    Ok(())
}

pub fn decode(bytes: &[u8]) -> Result<Projection, String> {
    let plan = parse(bytes)?;
    let read = read_table(&plan).ok_or("expected a single root read")?;
    let detail = detail(read, TYPE_URL)?;
    let scan = FixedWidthScan::decode(detail.value.as_slice()).map_err(|e| e.to_string())?;
    let hash = blake3::Hash::from_slice(&scan.file_blake3).map_err(|e| e.to_string())?;
    let schema = read.base_schema.as_ref().ok_or("missing schema")?;
    let types = &schema.r#struct.as_ref().ok_or("missing struct")?.types;
    if types.len() != scan.columns.len()
        || schema.names.len() != types.len()
        || scan.encoded_len() != detail.value.len()
    {
        return Err("invalid schema or unknown protobuf fields".into());
    }
    let mut fields = Vec::new();
    let mut columns = Vec::new();
    for ((name, ty), col) in schema.names.iter().zip(types).zip(scan.columns) {
        let field = Field {
            name: name.clone(),
            kind: scalar(ty).ok_or("unsupported column type")?,
            dimension: col.dimension,
            nullable: false,
        };
        let width = field.width().ok_or("invalid width")?;
        let spans = match (scan.rows, col.byte_offset) {
            (0, 0) => vec![],
            (0, _) => return Err("unexpected empty span offset".into()),
            (n, start) => vec![Span(Some(start), width, n, None)],
        };
        fields.push(field);
        columns.push(spans);
    }
    check_envelope(&plan, &fields, detail)?;
    let ranges = Ranges {
        version: None,
        sources: vec![String::new()],
        fields,
        groups: vec![Group {
            file: 0,
            rows: scan.rows,
            columns,
        }],
    };
    let rows = validate(&ranges, scan.file_size)?;
    Ok(Projection {
        ranges,
        rows,
        file_size: scan.file_size,
        hash,
    })
}

/// Validate logical and physical subtrees without resolving any grants.
pub fn validate_plan(bytes: &[u8], root: usize) -> Result<ValidatedPlan, String> {
    loom_ir_core::substrait::plan::validate(bytes, root, verify_leaf)
}

/// A single anonymous input. The plan and the typed decoder are validated
/// together, so loading a portable program never has to reassemble its leaf.
pub enum PortableInput {
    Fold(program::Input),
    Record(record::Input),
}

impl PortableInput {
    pub fn max_bytes(&self) -> usize {
        match self {
            Self::Fold(d) => d.max_bytes(),
            Self::Record(d) => d.max_bytes(),
        }
    }

    pub fn max_rows(&self) -> usize {
        match self {
            Self::Fold(d) => d.max_rows(),
            Self::Record(d) if d.layout().repeat() == record::record_input::Repeat::Once => 1,
            Self::Record(_) => program::MAX_ROWS as usize,
        }
    }

    fn verify(plan: &Plan) -> Result<Self, String> {
        let read = read_table(plan).ok_or("missing physical read")?;
        if detail(read, program::INPUT_URL).is_ok() {
            program::verify_input_plan(plan).map(Self::Fold)
        } else if detail(read, record::URL).is_ok() {
            record::verify_input_plan(plan).map(Self::Record)
        } else {
            Err("portable input must be an anonymous decoder".into())
        }
    }
}

/// Check the relational plan and capture the only permitted physical leaf.
/// Callers must still check the portable operator profile and host grants.
pub fn validate_portable_plan(
    bytes: &[u8],
) -> Result<(ValidatedPlan, Option<PortableInput>), String> {
    let mut input = None;
    let checked = loom_ir_core::substrait::plan::validate(bytes, 0, |leaf| {
        if input.is_some() {
            return Err("multiple portable inputs".into());
        }
        input = Some(PortableInput::verify(&parse(leaf)?)?);
        Ok(())
    })?;
    Ok((checked, input))
}

/// Check all relational branches, including physical programs in unselected
/// roots. The binder still checks live files and their digests when opened.
pub fn compile_plan(
    bytes: &[u8],
    tables: &[String],
    input: Option<&str>,
    root: usize,
) -> Result<String, String> {
    duckdb::bind(&validate_plan(bytes, root)?, tables, input)
}

fn verify_leaf(bytes: &[u8]) -> Result<(), String> {
    use loom_ir_core::{indexed, sidecar, substrait};
    if !substrait::is_bound(bytes) {
        let plan = parse(bytes)?;
        let read = read_table(&plan).ok_or("missing physical read")?;
        if detail(read, TYPE_URL).is_ok() {
            decode(bytes)?;
        } else if detail(read, program::INPUT_URL).is_ok() || detail(read, record::URL).is_ok() {
            PortableInput::verify(&plan)?;
        } else {
            program::verify(bytes)?;
        }
        return Ok(());
    }
    let overlay =
        sidecar::SidecarOverlay::decode(bytes).map_err(|e| format!("invalid binding: {e:?}"))?;
    if !substrait::is_indexed(&overlay.ir_bytes) {
        return Err("unsupported physical read".into());
    }
    indexed::Plan::verified(&overlay)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use substrait_prost::{plan_rel, read_rel::ReadType, rel};

    fn sample() -> (Field, FixedWidthScan) {
        (
            Field {
                name: "weight".into(),
                kind: Kind::F32,
                dimension: 3,
                nullable: false,
            },
            FixedWidthScan {
                file_size: 32,
                file_blake3: vec![7; 32],
                rows: 2,
                columns: vec![Column {
                    byte_offset: 8,
                    dimension: 3,
                }],
            },
        )
    }

    fn plan(field: Field, scan: FixedWidthScan) -> Plan {
        envelope(&[field], scan.encode_to_vec(), "external".into(), TYPE_URL)
    }

    #[test]
    fn bound_unsupported_scan_is_rejected_without_execution() {
        let mut unsupported = envelope(
            &[],
            vec![],
            "external".into(),
            "type.googleapis.com/example.UnsupportedScan",
        );
        unsupported.advanced_extensions = Some(substrait_prost::extensions::AdvancedExtension {
            enhancement: Some(Any {
                type_url: "type.googleapis.com/loom.physical.v1.Bindings".into(),
                value: vec![],
            }),
            ..Default::default()
        });
        unsupported
            .expected_type_urls
            .push("type.googleapis.com/loom.physical.v1.Bindings".into());
        let error = verify_leaf(&unsupported.encode_to_vec()).unwrap_err();
        assert!(error.contains("unsupported physical scan"), "{error}");
    }

    #[test]
    fn reads_external_plan_and_round_trips_fixed_width_ranges() {
        let (field, scan) = sample();
        let mut p = plan(field, scan);
        p.expected_type_urls.clear();
        let projection = decode(&p.encode_to_vec()).unwrap();
        assert_eq!(projection.rows, 2);
        let bytes = encode(&projection.ranges, projection.file_size, projection.hash).unwrap();
        assert_eq!(
            Plan::decode(&bytes[..]).unwrap().expected_type_urls,
            [TYPE_URL]
        );
        let check = decode(&bytes).unwrap();
        assert_eq!(check.hash.as_bytes(), &[7; 32]);
        assert_eq!(check.ranges.fields[0].name, "weight");
        assert!(matches!(
            check.ranges.groups[0].columns[0].as_slice(),
            [Span(Some(8), 12, 2, None)]
        ));
    }

    #[test]
    fn rejects_wrong_type_filters_extra_roots_and_bad_wire_data() {
        let (field, scan) = sample();
        let original = plan(field, scan);
        let mut p = original.clone();
        p.version.as_mut().unwrap().minor_number -= 1;
        assert!(decode(&p.encode_to_vec()).is_err());
        p = original.clone();
        p.relations.push(p.relations[0].clone());
        assert!(decode(&p.encode_to_vec()).is_err());
        for filter in [true, false] {
            p = original.clone();
            let Some(plan_rel::RelType::Root(root)) = &mut p.relations[0].rel_type else {
                panic!()
            };
            let Some(rel::RelType::Read(read)) = &mut root.input.as_mut().unwrap().rel_type else {
                panic!()
            };
            let Some(ReadType::ExtensionTable(t)) = &mut read.read_type else {
                panic!()
            };
            if filter {
                read.filter = Some(Default::default());
            } else {
                t.detail.as_mut().unwrap().type_url.push('!');
            }
            assert!(decode(&p.encode_to_vec()).is_err());
        }
        let mut bytes = original.encode_to_vec();
        assert!(decode(&bytes[..bytes.len() - 1]).is_err());
        bytes.extend([0xf8, 0x07, 0x01]); // unknown field 127
        assert!(decode(&bytes).is_err());
        assert!(decode(&vec![0; MAX_BYTES + 1]).is_err());
    }

    #[test]
    fn rejects_invalid_spans_schema_and_vector_budget() {
        let (field, scan) = sample();
        let reject = |s| assert!(decode(&plan(field.clone(), s).encode_to_vec()).is_err());
        let mut s = scan.clone();
        s.file_blake3.pop();
        reject(s);
        for offset in [9, u64::MAX] {
            let mut s = scan.clone();
            s.columns[0].byte_offset = offset;
            reject(s);
        }
        let mut s = scan.clone();
        s.columns[0].dimension = 0; // schema still declares a list
        reject(s);
        let mut s = scan.clone();
        s.rows = u64::MAX;
        reject(s);
        let mut s = scan.clone();
        s.columns.clear();
        reject(s);
        let mut s = scan;
        s.rows = 2048;
        s.columns[0].dimension = 8193;
        s.file_size = 8 + 2048 * 8193 * 4;
        assert!(decode(&plan(field, s).encode_to_vec())
            .err()
            .unwrap()
            .contains("budget"));
    }
}
