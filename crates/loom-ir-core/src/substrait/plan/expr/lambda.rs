//! Lexical scope for lambda parameters, independent of relation scopes.
//! An inline lambda may capture its caller. A named one is closed.
use super::*;
use expression::{lambda_invocation::LambdaType, Lambda};
use function_argument::ArgType;
use std::cell::RefCell;

struct Frame {
    named: Option<u32>,
    parameters: Vec<Expr>,
}

#[derive(Default)]
pub(super) struct Lambdas {
    definitions: HashMap<u32, Lambda>,
    frames: RefCell<Vec<Frame>>,
}

impl Lambdas {
    pub(super) fn active(&self) -> bool {
        !self.frames.borrow().is_empty()
    }

    pub(super) fn parameter(&self, steps: u32, field: i32) -> Result<Expr> {
        for (i, frame) in self.frames.borrow().iter().rev().enumerate() {
            if i == steps as usize {
                return frame
                    .parameters
                    .get(field as usize)
                    .cloned()
                    .ok_or_else(|| format!("lambda parameter {field} out of range"));
            }
            if frame.named.is_some() {
                break;
            }
        }
        Err(format!(
            "lambda parameter steps_out {steps} outside lexical scope"
        ))
    }

    fn get(&self, id: u32) -> Result<&Lambda> {
        self.definitions
            .get(&id)
            .ok_or_else(|| format!("unknown named lambda {id}"))
    }
}

impl Functions {
    pub(super) fn register_lambdas(&mut self, plan: &Plan) -> Result<()> {
        // Register the whole namespace first to allow forward references.
        for named in &plan.named_lambdas {
            let id = named.lambda_anchor;
            let def = named
                .lambda
                .as_ref()
                .ok_or_else(|| format!("missing named lambda {id}"))?;
            if self.lambdas.definitions.insert(id, def.clone()).is_some() {
                return Err(format!("duplicate lambda anchor {id}"));
            }
        }
        for named in &plan.named_lambdas {
            let id = named.lambda_anchor;
            let def = self.lambdas.get(id)?;
            // Validate even unused definitions. The placeholders are typed
            // from the declared parameters, and their SQL is never emitted.
            let params = self.lambda_parameters(def)?;
            let placeholders = params
                .into_iter()
                .map(|ty| Expr {
                    ty,
                    sql: "NULL".into(),
                })
                .collect();
            self.lambda_body(def, Some(id), placeholders, &[])
                .map_err(|e| format!("named_lambdas[{id}]: {e}"))?;
        }
        Ok(())
    }

    fn lambda_parameters(&self, def: &Lambda) -> Result<Vec<Type>> {
        let params = def.parameters.as_ref().ok_or("missing lambda parameters")?;
        if params.nullability != ty::Nullability::Required as i32
            || params.type_variation_reference != 0
        {
            return Err(
                "lambda parameters require a required struct with default variation".into(),
            );
        }
        params.types.iter().map(|t| self.resolve_type(t)).collect()
    }

    fn lambda_body(
        &self,
        def: &Lambda,
        id: Option<u32>,
        parameters: Vec<Expr>,
        cols: &[Expr],
    ) -> Result<Expr> {
        let body = def.body.as_deref().ok_or("missing lambda body")?;
        let mut frames = self.lambdas.frames.borrow_mut();
        if id.is_some() && frames.iter().any(|frame| frame.named == id) {
            return Err("cyclic named lambda dependency".into());
        }
        frames.push(Frame {
            named: id,
            parameters,
        });
        drop(frames);
        let prior = self.in_project.replace(false);
        let result = self.expr(body, if id.is_some() { &[] } else { cols });
        self.in_project.set(prior);
        self.lambdas.frames.borrow_mut().pop();
        result
    }

    fn lambda_symbol(&self) -> String {
        format!("__loom_lambda_{}", self.lambdas.frames.borrow().len())
    }

    pub(super) fn invoke(
        &self,
        call: &expression::LambdaInvocation,
        cols: &[Expr],
    ) -> Result<Expr> {
        let (def, id) = match call
            .lambda_type
            .as_ref()
            .ok_or("missing lambda invocation target")?
        {
            LambdaType::Lambda(def) => (def.as_ref(), None),
            LambdaType::NamedLambda(target) => (
                self.lambdas.get(target.lambda_reference)?,
                Some(target.lambda_reference),
            ),
        };
        let args = &call
            .arguments
            .as_ref()
            .ok_or("missing lambda arguments")?
            .fields;
        let expected = self.lambda_parameters(def)?;
        if args.len() != expected.len() {
            return Err("lambda invocation arity mismatch".into());
        }
        let args = self.exprs(args, cols)?;
        let symbol = self.lambda_symbol();
        let mut parameters = Vec::new();
        for (i, (value, ty)) in args.iter().zip(expected).enumerate() {
            if value.ty != ty {
                return Err(format!("lambda argument[{i}] type mismatch"));
            }
            parameters.push(Expr {
                sql: format!("struct_extract_at({symbol}, {})", i + 1),
                ty,
            });
        }
        let mut result = self.lambda_body(def, id, parameters, cols)?;
        if !args.is_empty() {
            // Bind arguments by value exactly once, even for multiple uses of
            // the same parameter. No plan-supplied name enters the SQL.
            result.sql = format!(
                "list_extract(list_transform([row({})], lambda {symbol}: {}), 1)",
                join(&args, ", "),
                result.sql
            );
        }
        Ok(result)
    }

    pub(super) fn list_function(
        &self,
        name: &str,
        f: &expression::ScalarFunction,
        cols: &[Expr],
    ) -> Result<Expr> {
        let [input, callback] = f.arguments.as_slice() else {
            return Err("expected list and lambda arguments".into());
        };
        if !f.options.is_empty() {
            return Err("unsupported list function option".into());
        }
        let Some(ArgType::Value(input)) = &input.arg_type else {
            return Err("expected list argument".into());
        };
        let input = self.expr(input, cols)?;
        let K::List(list) = kind(&input.ty)? else {
            return Err("expected list argument".into());
        };
        let element = list.r#type.as_deref().ok_or("missing list element type")?;
        let Some(ArgType::Value(callback)) = &callback.arg_type else {
            return Err("expected lambda argument".into());
        };
        let (def, id) = match callback.rex_type.as_ref() {
            Some(RexType::Lambda(def)) => (def.as_ref(), None),
            Some(RexType::NamedLambdaReference(target)) => (
                self.lambdas.get(target.lambda_reference)?,
                Some(target.lambda_reference),
            ),
            _ => return Err("unsupported dynamic function value".into()),
        };
        if self.lambda_parameters(def)?.as_slice() != std::slice::from_ref(element) {
            return Err("list element and lambda parameter types do not match".into());
        }
        let symbol = self.lambda_symbol();
        let body = self.lambda_body(
            def,
            id,
            vec![Expr {
                sql: symbol.clone(),
                ty: element.clone(),
            }],
            cols,
        )?;
        let args = format!("{}, lambda {symbol}: {}", input.sql, body.sql);
        let (ty, sql) = match name {
            "transform" => {
                let result = typed(K::List(Box::new(ty::List {
                    r#type: Some(Box::new(body.ty)),
                    nullability: list.nullability,
                    ..Default::default()
                })));
                (result, format!("list_transform({args})"))
            }
            _ if body.ty != bool_type(true) => {
                return Err("list predicate must return nullable boolean".into())
            }
            "filter" => (input.ty, format!("list_filter({args})")),
            "any_match" | "all_match" => {
                // list_reduce with an explicit identity preserves SQL's
                // three-valued logic, including null elements and empty lists.
                let (op, identity) = if name == "any_match" {
                    ("OR", "FALSE")
                } else {
                    ("AND", "TRUE")
                };
                (
                    bool_type(true),
                    format!(
                        "list_reduce(list_transform({args}), lambda a,b: a {op} b, {identity})"
                    ),
                )
            }
            _ => return Err("unsupported list function".into()),
        };
        let declared = self.resolve_type(
            f.output_type
                .as_ref()
                .ok_or("missing list function output_type")?,
        )?;
        if declared != ty {
            return Err("list function output_type mismatch".into());
        }
        cast_sql(&sql, &ty)
    }
}
