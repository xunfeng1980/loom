//! Audit a complete DuckDB bound tree without rebinding or running it.
//! The private JSON bridge carries resolved ordinals, types and table identities.

use crate::plan::{validate_plan, DuckDbPlan, LOOM_PLAN_MAX_BYTES};
use crate::{sql::MAX_COLUMNS, LoomSqlResult};
use prost::Message;
use serde::de::{value::MapAccessDeserializer, Deserializer, MapAccess, Visitor};
use serde::Deserialize;
use std::ffi::{c_char, CStr};
use std::panic::catch_unwind;
use substrait_prost::{
    execution_behavior::VariableEvaluationMode, plan_rel, ExecutionBehavior, Plan, PlanRel,
    RelRoot, Type, Version,
};

mod decimal;
mod expr;
#[cfg(feature = "jit")]
pub(crate) use expr::{Expr, ExprOp};
mod relation;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod type_tests;
mod types;

use types::Kind;

type Result<T> = std::result::Result<T, &'static CStr>;

// By default serde also accepts positional arrays for structs and tagged
// variants. Require named fields across this bridge so a missing or reordered
// key can never be interpreted as an unrelated attribute.
pub(crate) struct Object<T>(pub(crate) T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct NamedFields<T>(std::marker::PhantomData<T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for NamedFields<T> {
            type Value = Object<T>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a bound JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(
                self,
                fields: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                T::deserialize(MapAccessDeserializer::new(fields)).map(Object)
            }
        }
        d.deserialize_map(NamedFields(std::marker::PhantomData))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    names: Vec<String>,
    types: Vec<String>,
    grants: Vec<String>,
    root: relation::Node,
}

#[derive(Clone, Copy)]
struct Field {
    kind: Kind,
    nullable: bool,
}

impl Field {
    fn new(ty: &str, nullable: bool) -> Result<Self> {
        let kind = Kind::from_catalog(ty)?;
        if kind == Kind::I128 {
            return Err(c"HUGEINT only supported as integer SUM output");
        }
        Ok(Self { kind, nullable })
    }

    fn at(fields: &[Self], index: usize) -> Result<Self> {
        fields.get(index).copied().ok_or(c"unresolved bound column")
    }

    fn ty(self) -> Type {
        self.kind.ty(self.nullable)
    }
}

// No diagnostic is derived from input text. Serde and verifier errors may
// otherwise include sensitive query literals, output names or identifiers.
enum Outcome {
    Verified(Vec<u8>),
    Unsupported(&'static CStr),
    Denied(Vec<u8>),
    Rejected,
    Error,
}

impl Outcome {
    fn write(self, out: &mut LoomSqlResult) -> i32 {
        let (status, plan, diagnostic) = match self {
            Self::Verified(bytes) => (0, Some(bytes), None),
            Self::Unsupported(reason) => (1, None, Some(reason)),
            Self::Denied(bytes) => (2, Some(bytes), Some(c"named table not granted")),
            Self::Rejected => (3, None, Some(c"Substrait verifier rejected bound plan")),
            Self::Error => (4, None, Some(c"invalid bound plan or internal audit error")),
        };
        if let Some(text) = diagnostic {
            out.text = text.to_owned().into_raw();
        }
        if let Some(bytes) = plan {
            out.len = bytes.len();
            out.bytes = Box::into_raw(bytes.into_boxed_slice()).cast();
        }
        status
    }
}

fn audit(json: &[u8]) -> Outcome {
    if json.len() > LOOM_PLAN_MAX_BYTES {
        return Outcome::Unsupported(c"bound tree exceeds 1 MiB");
    }
    let Object(Request {
        names,
        types,
        grants,
        root,
    }) = match serde_json::from_slice(json) {
        Ok(request) => request,
        Err(e) if e.is_data() => return Outcome::Unsupported(c"unsupported bound tree shape"),
        Err(_) => return Outcome::Error,
    };
    if names.len() > MAX_COLUMNS || grants.len() > 2048 {
        return Outcome::Unsupported(c"too many result names or table grants");
    }
    let mut plan = Plan {
        version: Some(Version {
            minor_number: 110,
            producer: "loom-duckdb".into(),
            ..Default::default()
        }),
        execution_behavior: Some(ExecutionBehavior {
            variable_eval_mode: VariableEvaluationMode::PerPlan as i32,
        }),
        ..Default::default()
    };
    let (input, fields) = match root.lower(&mut plan, 0) {
        Ok(result) => result,
        Err(reason) => return Outcome::Unsupported(reason),
    };
    if fields.len() != names.len()
        || fields.len() != types.len()
        || fields
            .iter()
            .zip(types)
            .any(|(f, t)| Kind::from_catalog(&t).ok() != Some(f.kind))
    {
        return Outcome::Unsupported(c"bound result schema mismatch");
    }
    plan.relations.push(PlanRel {
        rel_type: Some(plan_rel::RelType::Root(RelRoot {
            input: Some(input),
            names,
        })),
        ..Default::default()
    });
    if plan.encoded_len() > LOOM_PLAN_MAX_BYTES {
        return Outcome::Unsupported(c"Substrait plan exceeds 1 MiB");
    }
    let bytes = plan.encode_to_vec();
    let Ok(checked) = validate_plan(&bytes, 0) else {
        return Outcome::Rejected;
    };
    if checked.check_capabilities().is_err() {
        return Outcome::Unsupported(c"unsupported DuckDB capability");
    }
    if checked.authorize(&grants, None).is_err() {
        return Outcome::Denied(bytes);
    }
    Outcome::Verified(bytes)
}

/// Inspect the bound tree supplied by the extension. Returns 0 for verified
/// and authorized, 1 for unsupported, 2 for denied, 3 for rejected, 4 on error.
/// Only 0 and 2 return verified plan bytes. Free non-null buffers with
/// loom_free_bytes and loom_free_cstr. The plan may contain sensitive values.
///
/// # Safety
/// json must be a NUL-terminated string. out must be writable, exclusively
/// accessible and disjoint from the input.
#[no_mangle]
pub unsafe extern "C" fn loom_duckdb_audit(json: *const c_char, out: *mut LoomSqlResult) -> i32 {
    if out.is_null() {
        return 4;
    }
    out.write(LoomSqlResult::default());
    catch_unwind(|| {
        if json.is_null() {
            Outcome::Error
        } else {
            audit(CStr::from_ptr(json).to_bytes())
        }
        .write(&mut *out)
    })
    .unwrap_or_else(|_| Outcome::Error.write(&mut *out))
}
