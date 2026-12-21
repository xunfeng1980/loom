use super::{wire as w, *};
use crate::indexed::{Extra, Group, Plan as Ranges, Span};
use w::span::Extra as Layout;
use w::DataType as D;

fn encode_span(span: &Span) -> w::Span {
    let extra = span.3.as_ref().map(|layout| match layout {
        Extra::Tail(parts) => Layout::Tail(w::Tail {
            parts: parts
                .iter()
                .map(|&(offset, length)| w::Slice { offset, length })
                .collect(),
        }),
        Extra::Fsst { table, ends } => Layout::Fsst(w::Fsst {
            table: *table,
            ends: ends.clone(),
        }),
    });
    w::Span {
        offset: span.0,
        width: span.1,
        count: span.2,
        extra,
    }
}
fn decode_span(s: w::Span) -> Span {
    Span(
        s.offset,
        s.width,
        s.count,
        s.extra.map(|layout| match layout {
            Layout::Tail(t) => {
                Extra::Tail(t.parts.into_iter().map(|p| (p.offset, p.length)).collect())
            }
            Layout::Fsst(f) => Extra::Fsst {
                table: f.table,
                ends: f.ends,
            },
        }),
    )
}

pub(super) fn plan(r: &Ranges) -> Plan {
    let fields = r
        .fields
        .iter()
        .map(|f| w::Field {
            name: f.name.clone(),
            kind: index_type(f.kind) as i32,
            dimension: f.dimension,
            nullable: f.nullable,
        })
        .collect();
    let groups = r
        .groups
        .iter()
        .map(|g| w::Group {
            file: g.file as u64,
            rows: g.rows,
            columns: g
                .columns
                .iter()
                .map(|c| w::Column {
                    runs: c.iter().map(encode_span).collect(),
                })
                .collect(),
        })
        .collect();
    let scan = w::IndexedScan {
        version: r.version,
        sources: r.sources.clone(),
        fields,
        groups,
    };
    envelope(&r.fields, scan.encode_to_vec(), "loom".into(), INDEXED)
}

pub(crate) fn encode_indexed(r: &Ranges) -> Result<Vec<u8>, String> {
    let plan = plan(r);
    if plan.encoded_len() > MAX_BYTES {
        return Err("indexed plan exceeds 128 MiB".into());
    }
    Ok(plan.encode_to_vec())
}

pub(crate) fn decode_indexed(bytes: &[u8]) -> Result<Ranges, String> {
    let p: Plan = parse(bytes)?;
    physical_type(&p)?;
    let scan: w::IndexedScan = parse(payload(&p, INDEXED)?)?;
    let fields = scan
        .fields
        .into_iter()
        .map(|f| {
            let kind = match f.kind() {
                D::I32 => Kind::I32,
                D::I64 => Kind::I64,
                D::F32 => Kind::F32,
                D::F64 => Kind::F64,
                D::Binary => Kind::Binary,
                D::Utf8 => Kind::Utf8,
                _ => return Err("bad indexed type"),
            };
            Ok(Field {
                name: f.name,
                kind,
                dimension: f.dimension,
                nullable: f.nullable,
            })
        })
        .collect::<Result<_, &str>>()?;
    let groups = scan
        .groups
        .into_iter()
        .map(|g| {
            Ok(Group {
                file: usize::try_from(g.file).map_err(|_| "input number overflow")?,
                rows: g.rows,
                columns: g
                    .columns
                    .into_iter()
                    .map(|c| c.runs.into_iter().map(decode_span).collect())
                    .collect(),
            })
        })
        .collect::<Result<_, &str>>()?;
    let r = Ranges {
        version: scan.version,
        sources: scan.sources,
        fields,
        groups,
    };
    check(&p, plan(&r))?;
    Ok(r)
}
