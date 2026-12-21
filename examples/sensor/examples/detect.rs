use std::error::Error;
use std::path::PathBuf;

use loom_sensor::sensor_layout;
use prost::Message;
use substrait_l2core::{
    builder::{field, if_then, literal, project, PlanBuilder},
    proto::{
        expression::literal::LiteralType,
        r#type::{self as ty, Nullability},
        Plan, Type,
    },
    record::{record_field, RecordField},
};

fn i32_type() -> Type {
    Type {
        kind: Some(ty::Kind::I32(ty::I32 {
            nullability: Nullability::Required as i32,
            ..Default::default()
        })),
    }
}

fn boolean() -> Type {
    Type {
        kind: Some(ty::Kind::Bool(ty::Boolean {
            nullability: Nullability::Required as i32,
            ..Default::default()
        })),
    }
}

fn text(value: &str) -> substrait_l2core::proto::Expression {
    literal(LiteralType::String(value.into()))
}

fn detect(variant: &str) -> Result<Plan, Box<dyn Error>> {
    let mut layout = sensor_layout();
    if variant == "wide-input" {
        layout.row.push(RecordField {
            name: "extra".into(),
            kind: record_field::Kind::U1 as i32,
            ..Default::default()
        });
    }
    let input = substrait_l2core::builder::record(&layout)?;
    let mut builder = PlanBuilder::new();
    let reducer = if variant == "both-negative" {
        "greatest:any"
    } else {
        "least:any"
    };
    let extreme = builder.function("comparison", reducer, vec![field(0), field(1)], i32_type());
    let comparison = if variant == "wrong-rule" {
        "gt:any_any"
    } else {
        "lt:any_any"
    };
    let predicate = builder.function(
        "comparison",
        comparison,
        vec![extreme, literal(LiteralType::I32(0))],
        boolean(),
    );
    let alert = if variant == "invalid-status" {
        "BAD"
    } else {
        "ALERT"
    };
    let mut branches = vec![(predicate, text(alert))];
    if variant == "budget" {
        for _ in 0..64 {
            branches.push((literal(LiteralType::Boolean(false)), text("OK")));
        }
    }
    let status = if_then(branches, text("OK"));
    let output = project(input, vec![status])?;
    Ok(builder.root(output, vec!["status".into()]))
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let variant = args.next().unwrap_or_else(|| "normal".into());
    let output = PathBuf::from(args.next().unwrap_or_else(|| "detect.plan".into()));
    if args.next().is_some()
        || !matches!(
            variant.as_str(),
            "normal" | "both-negative" | "wide-input" | "budget" | "wrong-rule" | "invalid-status"
        )
    {
        return Err(
            "usage: detect [normal|both-negative|wide-input|budget|wrong-rule|invalid-status] [OUTPUT]"
                .into(),
        );
    }
    let plan = detect(&variant)?;
    let bytes = plan.encode_to_vec();
    substrait_l2core::Program::load(&bytes)?;
    std::fs::write(output, bytes)?;
    Ok(())
}
