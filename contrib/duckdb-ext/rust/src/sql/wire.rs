//! Small constructors for the pinned Substrait 0.110.0 wire format.

use loom_ffi::plan::NUMERIC_URN;
use substrait_prost::{
    expression::{self, field_reference, reference_segment, RexType},
    extensions::{
        simple_extension_declaration::{ExtensionFunction, ExtensionType, MappingType},
        SimpleExtensionDeclaration, SimpleExtensionUrn,
    },
    function_argument::ArgType,
    rel::RelType,
    Expression, FunctionArgument, Plan, Rel,
};

pub(crate) fn rel(node: RelType) -> Rel {
    Rel {
        rel_type: Some(node),
    }
}

pub(crate) fn col(index: usize) -> Expression {
    use field_reference::{ReferenceType::DirectReference, RootType::RootReference};
    let field = reference_segment::StructField {
        field: index as i32,
        child: None,
    };
    let reference = expression::ReferenceSegment {
        reference_type: Some(reference_segment::ReferenceType::StructField(Box::new(
            field,
        ))),
    };
    Expression {
        rex_type: Some(RexType::Selection(Box::new(expression::FieldReference {
            reference_type: Some(DirectReference(reference)),
            root_type: Some(RootReference(Default::default())),
        }))),
    }
}

pub(crate) fn lit(value: expression::literal::LiteralType) -> Expression {
    Expression {
        rex_type: Some(RexType::Literal(expression::Literal {
            literal_type: Some(value),
            ..Default::default()
        })),
    }
}

pub(crate) fn arg(value: Expression) -> FunctionArgument {
    FunctionArgument {
        arg_type: Some(ArgType::Value(value)),
    }
}

// Anchors are local to a Plan and assigned in order of first use. Both
// library and signature come from the compiler's closed overload list.
fn library_id(plan: &mut Plan, library: &str) -> u32 {
    let urn = match library {
        NUMERIC_URN => NUMERIC_URN.to_owned(),
        _ => format!("extension:io.substrait:functions_{library}"),
    };
    plan.extension_urns
        .iter()
        .position(|u| u.urn == urn)
        .unwrap_or_else(|| {
            let index = plan.extension_urns.len();
            plan.extension_urns.push(SimpleExtensionUrn {
                urn,
                extension_urn_anchor: index as u32,
            });
            index
        }) as u32
}

// Type anchors and function anchors use independent namespaces. The
// producer has a single extension type, shared by all integer sums.
pub(crate) const I128_ANCHOR: u32 = 1;

pub(crate) fn declare_i128(plan: &mut Plan) {
    if plan.extensions.iter().any(|e| {
        matches!(&e.mapping_type,
        Some(MappingType::ExtensionType(t)) if t.type_anchor == I128_ANCHOR)
    }) {
        return;
    }
    let ty = ExtensionType {
        extension_urn_reference: library_id(plan, NUMERIC_URN),
        type_anchor: I128_ANCHOR,
        name: "i128".into(),
    };
    plan.extensions.push(SimpleExtensionDeclaration {
        mapping_type: Some(MappingType::ExtensionType(ty)),
    });
}

pub(crate) fn declare(plan: &mut Plan, library: &str, name: &str) -> u32 {
    let library_id = library_id(plan, library);
    for declaration in &plan.extensions {
        if let Some(MappingType::ExtensionFunction(f)) = &declaration.mapping_type {
            if f.extension_urn_reference == library_id && f.name == name {
                return f.function_anchor;
            }
        }
    }
    let function_anchor = plan.extensions.len() as u32;
    let f = ExtensionFunction {
        extension_urn_reference: library_id,
        function_anchor,
        name: name.into(),
    };
    plan.extensions.push(SimpleExtensionDeclaration {
        mapping_type: Some(MappingType::ExtensionFunction(f)),
    });
    function_anchor
}
