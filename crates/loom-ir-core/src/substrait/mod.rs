//! Typed Substrait 0.110 physical reads. Decoding validates the wire profile,
//! not the program or input. Call the verifier before admitting a program.
use prost::Message;
use prost_types::Any;
use substrait_prost::{
    plan_rel, r#type as ty,
    read_rel::{ExtensionTable, ReadType},
    rel, NamedStruct, Plan, PlanRel, ReadRel, Rel, RelRoot, Type, Version,
};

use crate::{
    indexed::{Field, Kind},
    l2_core::*,
};
mod wire {
    include!(concat!(env!("OUT_DIR"), "/loom.physical.v1.rs"));
}
mod index;
mod kernel;
pub mod plan;
pub(crate) use index::{decode_indexed, encode_indexed};
#[cfg(test)]
mod tests;

const KERNEL: &str = "type.googleapis.com/loom.physical.v1.Kernel";
const INDEXED: &str = "type.googleapis.com/loom.physical.v1.IndexedScan";
const BINDINGS: &str = "type.googleapis.com/loom.physical.v1.Bindings";
const MAX_BYTES: usize = 128 << 20;
const REQUIRED: i32 = ty::Nullability::Required as i32;

fn nullability(nullable: bool) -> i32 {
    if nullable {
        ty::Nullability::Nullable as i32
    } else {
        REQUIRED
    }
}
fn index_type(kind: Kind) -> wire::DataType {
    match kind {
        Kind::F32 => wire::DataType::F32,
        Kind::F64 => wire::DataType::F64,
        Kind::I32 => wire::DataType::I32,
        Kind::I64 => wire::DataType::I64,
        Kind::Utf8 => wire::DataType::Utf8,
        Kind::Binary => wire::DataType::Binary,
    }
}
fn column_type(field: &Field) -> Type {
    let n = nullability(field.nullable);
    let scalar = primitive(
        index_type(field.kind),
        if field.dimension == 0 { n } else { REQUIRED },
    );
    if field.dimension == 0 {
        return scalar;
    }
    Type {
        kind: Some(ty::Kind::List(Box::new(ty::List {
            r#type: Some(Box::new(scalar)),
            nullability: n,
            ..Default::default()
        }))),
    }
}

fn primitive(kind: wire::DataType, nullability: i32) -> Type {
    use ty::Kind as T;
    use wire::DataType as D;
    let kind = match kind {
        D::Boolean => T::Bool(ty::Boolean {
            nullability,
            ..Default::default()
        }),
        D::I32 => T::I32(ty::I32 {
            nullability,
            ..Default::default()
        }),
        D::I64 => T::I64(ty::I64 {
            nullability,
            ..Default::default()
        }),
        D::F32 => T::Fp32(ty::Fp32 {
            nullability,
            ..Default::default()
        }),
        D::F64 => T::Fp64(ty::Fp64 {
            nullability,
            ..Default::default()
        }),
        D::Utf8 => T::String(ty::String {
            nullability,
            ..Default::default()
        }),
        D::Binary => T::Binary(ty::Binary {
            nullability,
            ..Default::default()
        }),
        _ => unreachable!("internal output types are exhaustively mapped"),
    };
    Type { kind: Some(kind) }
}

/// Build the single-root read profile shared with FixedWidthScan and DecodeScan.
pub fn envelope(fields: &[Field], payload: Vec<u8>, producer: String, url: &str) -> Plan {
    read_plan(
        fields.iter().map(|f| (f.name.clone(), column_type(f))),
        payload,
        producer,
        url,
    )
}
/// Build a physical read from an extension-specific, validated flat schema.
pub fn read_plan(
    fields: impl Iterator<Item = (String, Type)>,
    payload: Vec<u8>,
    producer: String,
    url: &str,
) -> Plan {
    let (names, types) = fields.unzip();
    let schema = NamedStruct {
        names,
        r#struct: Some(ty::Struct {
            types,
            nullability: REQUIRED,
            ..Default::default()
        }),
    };
    let names = schema.names.clone();
    let read = ReadRel {
        base_schema: Some(schema),
        read_type: Some(ReadType::ExtensionTable(ExtensionTable {
            detail: Some(Any {
                type_url: url.into(),
                value: payload,
            }),
        })),
        ..Default::default()
    };
    Plan {
        version: Some(Version {
            minor_number: 110,
            producer,
            ..Default::default()
        }),
        expected_type_urls: vec![url.into()],
        relations: vec![PlanRel {
            rel_type: Some(plan_rel::RelType::Root(RelRoot {
                input: Some(Rel {
                    rel_type: Some(rel::RelType::Read(Box::new(read))),
                }),
                names,
            })),
            ..Default::default()
        }],
        ..Default::default()
    }
}

pub fn read_table(plan: &Plan) -> Option<&ReadRel> {
    let [relation] = plan.relations.as_slice() else {
        return None;
    };
    let plan_rel::RelType::Root(root) = relation.rel_type.as_ref()? else {
        return None;
    };
    let rel::RelType::Read(read) = root.input.as_ref()?.rel_type.as_ref()? else {
        return None;
    };
    Some(read)
}

pub fn detail<'a>(read: &'a ReadRel, url: &str) -> Result<&'a Any, String> {
    let Some(ReadType::ExtensionTable(table)) = &read.read_type else {
        return Err("expected extension_table".into());
    };
    table
        .detail
        .as_ref()
        .filter(|a| a.type_url == url)
        .ok_or_else(|| "unknown scan type".into())
}

fn parse<M: Message + Default>(bytes: &[u8]) -> Result<M, String> {
    if bytes.len() > MAX_BYTES {
        return Err("Substrait plan exceeds 128 MiB".into());
    }
    let message = M::decode(bytes).map_err(|e| format!("invalid protobuf: {e}"))?;
    if message.encoded_len() != bytes.len() {
        return Err("unknown or noncanonical protobuf fields".into());
    }
    Ok(message)
}

fn payload<'a>(plan: &'a Plan, url: &str) -> Result<&'a [u8], String> {
    Ok(&detail(read_table(plan).ok_or("expected one root read")?, url)?.value)
}

// Reconstruct the supported profile to reject ignored filters, schema drift,
// extra relations, version mismatch and unsupported semantic enhancements.
fn check(plan: &Plan, mut expected: Plan) -> Result<(), String> {
    if let (Some(version), Some(want)) = (&plan.version, &mut expected.version) {
        want.producer.clone_from(&version.producer);
    }
    if plan != &expected {
        return Err("unsupported Substrait feature or inconsistent schema".into());
    }
    Ok(())
}

pub fn encode_l2core_program(program: &L2CoreProgram) -> Vec<u8> {
    kernel::plan(program).encode_to_vec()
}

pub fn decode_l2core_program(bytes: &[u8]) -> Result<L2CoreProgram, String> {
    let plan: Plan = parse(bytes)?;
    let kernel: wire::Kernel = parse(payload(&plan, KERNEL)?)?;
    let program = kernel::lower(kernel)?;
    check(&plan, kernel::plan(&program))?;
    Ok(program)
}

pub fn l2core_program_hash(program: &L2CoreProgram) -> String {
    crate::sidecar::compute_chunk_hash(&encode_l2core_program(program))
}

pub fn is_indexed(bytes: &[u8]) -> bool {
    parse::<Plan>(bytes).is_ok_and(|p| payload(&p, INDEXED).is_ok())
}

fn physical_type(plan: &Plan) -> Result<&str, String> {
    let [url] = plan.expected_type_urls.as_slice() else {
        return Err("expected one physical scan URL".into());
    };
    if !matches!(url.as_str(), KERNEL | INDEXED) {
        return Err("unsupported physical scan".into());
    }
    payload(plan, url)?;
    Ok(url)
}

use crate::sidecar::ChunkBinding;

pub(crate) fn bind(bytes: &[u8], bindings: &[ChunkBinding]) -> Result<Vec<u8>, String> {
    let mut plan: Plan = parse(bytes)?;
    physical_type(&plan)?;
    if plan.advanced_extensions.is_some() || bindings.len() > u16::MAX as usize {
        return Err("invalid binding set".into());
    }
    let inputs = bindings
        .iter()
        .map(|b| wire::Binding {
            granule_id: b.granule_id.clone(),
            offset: b.host_data_range.0,
            length: b.host_data_range.1,
            content_hash: b.content_hash.clone(),
            ir_identity: b.ir_identity.clone(),
        })
        .collect();
    plan.advanced_extensions = Some(substrait_prost::extensions::AdvancedExtension {
        enhancement: Some(Any {
            type_url: BINDINGS.into(),
            value: wire::Bindings { inputs }.encode_to_vec(),
        }),
        ..Default::default()
    });
    plan.expected_type_urls.push(BINDINGS.into());
    if plan.encoded_len() > MAX_BYTES {
        return Err("bound plan exceeds 128 MiB".into());
    }
    Ok(plan.encode_to_vec())
}

pub(crate) fn unbind(bytes: &[u8]) -> Result<(Vec<u8>, Vec<ChunkBinding>), String> {
    let mut plan: Plan = parse(bytes)?;
    let enhancement = plan
        .advanced_extensions
        .take()
        .filter(|e| e.optimization.is_empty())
        .and_then(|e| e.enhancement)
        .filter(|e| e.type_url == BINDINGS)
        .ok_or("missing or unsupported Bindings enhancement")?;
    if plan.expected_type_urls.pop().as_deref() != Some(BINDINGS) {
        return Err("missing bindings URL".into());
    }
    physical_type(&plan)?;
    let wire::Bindings { inputs } = parse(&enhancement.value)?;
    if inputs.len() > u16::MAX as usize {
        return Err("too many bindings".into());
    }
    let bindings = inputs
        .into_iter()
        .map(|b| ChunkBinding {
            granule_id: b.granule_id,
            host_data_range: (b.offset, b.length),
            content_hash: b.content_hash,
            ir_identity: b.ir_identity,
        })
        .collect();
    Ok((plan.encode_to_vec(), bindings))
}

/// Classify only. The binding and the entire scan must pass validation at open.
pub fn is_bound(bytes: &[u8]) -> bool {
    parse::<Plan>(bytes).is_ok_and(|p| {
        p.expected_type_urls
            .last()
            .is_some_and(|url| url == BINDINGS)
    })
}
