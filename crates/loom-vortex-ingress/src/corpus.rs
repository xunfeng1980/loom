//! Deterministic equivalence-class corpus for typed Indexed physical plans.
//!
//! The corpus varies schema shape, span counts, nullability and FSST spans. It
//! contains physical byte locations only; value decoding remains covered by the
//! Vortex reader and roundtrip suites.
//!
//! # Usage
//!
//! ```rust,no_run
//! use loom_vortex_ingress::corpus::CorpusBuilder;
//!
//! let plans = CorpusBuilder::default()
//!     .schema_variants(10)
//!     .span_counts(1..=3)
//!     .build();
//! ```

use loom_ir_core::indexed::{Extra, Field, Group, Kind, Plan, Span, FSST_TABLE_SIZE};

/// Builder for a typed Indexed corpus.
#[derive(Debug, Clone)]
pub struct CorpusBuilder {
    /// How many distinct schema shapes to generate.
    pub schema_variants: usize,
    /// Range of physical span counts per column to explore.
    pub span_count_range: std::ops::RangeInclusive<usize>,
    /// Whether to include nullable columns and null spans.
    pub include_nullable: bool,
    /// Whether to add cases with FSST string and binary spans.
    pub include_fsst: bool,
}

impl Default for CorpusBuilder {
    fn default() -> Self {
        Self {
            schema_variants: 20,
            span_count_range: 1..=3,
            include_nullable: true,
            include_fsst: true,
        }
    }
}

impl CorpusBuilder {
    pub fn schema_variants(mut self, n: usize) -> Self {
        self.schema_variants = n;
        self
    }

    pub fn span_counts(mut self, range: std::ops::RangeInclusive<usize>) -> Self {
        self.span_count_range = range;
        self
    }

    pub fn with_nullable(mut self, yes: bool) -> Self {
        self.include_nullable = yes;
        self
    }

    pub fn with_fsst(mut self, yes: bool) -> Self {
        self.include_fsst = yes;
        self
    }

    /// Build the full typed plan corpus.
    pub fn build(&self) -> Vec<Plan> {
        let mut corpus = Vec::new();
        for schema_idx in 0..self.schema_variants {
            for span_count in self.span_count_range.clone().filter(|&n| n > 0) {
                corpus.push(mk_plan(
                    schema_idx,
                    span_count,
                    self.include_nullable,
                    false,
                ));
                if self.include_fsst && has_variable_width(schema_idx) {
                    corpus.push(mk_plan(schema_idx, span_count, self.include_nullable, true));
                }
            }
        }
        corpus
    }
}

fn kind(idx: usize) -> Kind {
    const KINDS: [Kind; 6] = [
        Kind::I32,
        Kind::I64,
        Kind::F32,
        Kind::F64,
        Kind::Utf8,
        Kind::Binary,
    ];
    KINDS[idx % KINDS.len()]
}

fn column_count(schema_idx: usize) -> usize {
    1 + schema_idx % 4
}

fn has_variable_width(schema_idx: usize) -> bool {
    (0..column_count(schema_idx)).any(|c| matches!(kind(schema_idx + c), Kind::Utf8 | Kind::Binary))
}

fn mk_plan(schema_idx: usize, span_count: usize, nullable: bool, fsst: bool) -> Plan {
    let fields = (0..column_count(schema_idx))
        .map(|c| Field {
            name: format!("col{c}"),
            kind: kind(schema_idx + c),
            dimension: 0,
            nullable: nullable && (schema_idx + c).is_multiple_of(2),
        })
        .collect::<Vec<_>>();
    let columns = fields
        .iter()
        .enumerate()
        .map(|(c, field)| mk_spans(field, c, span_count, fsst))
        .collect();
    Plan {
        version: None,
        sources: vec![String::new()],
        fields,
        groups: vec![Group {
            file: 0,
            rows: (span_count * 2) as u64,
            columns,
        }],
    }
}

fn mk_spans(field: &Field, column: usize, span_count: usize, fsst: bool) -> Vec<Span> {
    let null_count = u64::from(field.nullable);
    let data_rows = (span_count * 2) as u64 - null_count;
    let mut spans = Vec::with_capacity(span_count + 1);
    if field.nullable {
        spans.push(Span(None, 0, 1, None));
    }
    for index in 0..span_count {
        let rows = if index + 1 == span_count {
            data_rows - 2 * (span_count - 1) as u64
        } else {
            2
        };
        let offset = FSST_TABLE_SIZE + (column * 4096 + index * 64) as u64;
        if fsst && field.width().is_none() {
            spans.push(Span(
                Some(offset),
                rows * 3,
                rows,
                Some(Extra::Fsst {
                    table: 0,
                    ends: (1..=rows).map(|end| (end * 3) as u32).collect(),
                }),
            ));
        } else {
            spans.push(Span(Some(offset), field.width().unwrap_or(5), rows, None));
        }
    }
    spans
}

/// Minimum single-file input size that validates every range in a corpus plan.
pub fn input_size(plan: &Plan) -> u64 {
    let mut size = FSST_TABLE_SIZE;
    for group in &plan.groups {
        for spans in &group.columns {
            for Span(offset, width, rows, extra) in spans {
                let start = offset.unwrap_or(0);
                let len = match extra {
                    Some(Extra::Fsst { .. }) => *width,
                    Some(Extra::Tail(_)) | None => width.saturating_mul(*rows),
                };
                size = size.max(start.saturating_add(len));
                if let Some(Extra::Fsst { table, .. }) = extra {
                    size = size.max(table.saturating_add(FSST_TABLE_SIZE));
                }
                if let Some(Extra::Tail(tail)) = extra {
                    for (offset, len) in tail {
                        size = size.max(offset.saturating_add(*len));
                    }
                }
            }
        }
    }
    size
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_builder_produces_valid_typed_plans() {
        let corpus = CorpusBuilder::default().build();
        assert!(!corpus.is_empty(), "default corpus must not be empty");
        for (idx, plan) in corpus.iter().enumerate() {
            assert_eq!(
                plan.validate(&[input_size(plan)]),
                Ok(plan.groups[0].rows),
                "invalid corpus plan {idx}"
            );
        }
    }

    #[test]
    fn typed_overlays_roundtrip_with_bindings() {
        for plan in CorpusBuilder::default()
            .schema_variants(6)
            .span_counts(1..=3)
            .build()
        {
            let field_count = plan.fields.len();
            let expected_rows = plan.groups[0].rows;
            let overlay = plan
                .overlay(vec![(input_size(&plan), "corpus-input".into())])
                .unwrap();
            let (decoded, rows) = Plan::verified(&overlay).unwrap();
            assert_eq!(rows, expected_rows);
            assert_eq!(decoded.fields.len(), field_count);
            assert_eq!(decoded.version, None);
            assert_eq!(decoded.sources, [""]);
            assert_eq!(overlay.bindings.len(), 1);
            assert_eq!(overlay.bindings[0].granule_id, "input.0");
        }
    }

    #[test]
    fn nullable_flag_controls_null_spans() {
        let with_nulls = CorpusBuilder::default()
            .schema_variants(4)
            .span_counts(1..=1)
            .with_nullable(true)
            .with_fsst(false)
            .build();
        assert!(with_nulls.iter().any(|plan| plan.groups[0]
            .columns
            .iter()
            .flatten()
            .any(|span| span.0.is_none())));

        let without_nulls = CorpusBuilder::default()
            .schema_variants(4)
            .span_counts(1..=1)
            .with_nullable(false)
            .with_fsst(false)
            .build();
        assert!(without_nulls.iter().all(|plan| {
            plan.fields.iter().all(|field| !field.nullable)
                && plan.groups[0]
                    .columns
                    .iter()
                    .flatten()
                    .all(|span| span.0.is_some())
        }));
    }

    #[test]
    fn fsst_flag_controls_typed_fsst_spans() {
        let has_fsst = |plan: &Plan| {
            plan.groups[0]
                .columns
                .iter()
                .flatten()
                .any(|span| matches!(&span.3, Some(Extra::Fsst { .. })))
        };
        let enabled = CorpusBuilder::default()
            .schema_variants(6)
            .span_counts(1..=2)
            .with_fsst(true)
            .build();
        assert!(enabled.iter().any(has_fsst));

        let disabled = CorpusBuilder::default()
            .schema_variants(6)
            .span_counts(1..=2)
            .with_fsst(false)
            .build();
        assert!(disabled.iter().all(|plan| !has_fsst(plan)));
    }
}
