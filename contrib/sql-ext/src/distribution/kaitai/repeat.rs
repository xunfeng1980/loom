//! Nested arrays have no independent row axis. Expand to nullable columns
//! and validate the bound, even when a SQL projection omits the entire array.
use super::*;

const DYNAMIC_LIMIT: i64 = 4;

fn position_test(op: RecordOp) -> Result<RecordExpr> {
    combine(
        single(Term::Op(RecordOp::Position.into())),
        single(Term::Op(RecordOp::Length.into())),
        op,
    )
}

impl<'a> Lower<'a> {
    pub(super) fn nested_repeat(
        &mut self,
        scope: &Scope<'a>,
        node: &Yaml,
        slot: Slot,
    ) -> Result<()> {
        let mode = node["repeat"].string()?;
        let first = self.out.len();
        let mut limit = DYNAMIC_LIMIT;
        let mut dynamic_count = None;
        if mode == "expr" {
            let count = self.expr(scope, &node["repeat-expr"], Usage::Normal)?;
            if let [RecordTerm {
                kind: Some(Term::Integer(n)),
            }] = count.terms.as_slice()
            {
                ensure!((1..=128).contains(n), "nested repeat count outside 1..128");
                limit = *n;
            } else {
                let current = single(Term::Op(RecordOp::Current.into()));
                let valid = combine(
                    combine(current.clone(), single(Term::Integer(0)), RecordOp::Ge)?,
                    combine(current, single(Term::Integer(limit)), RecordOp::Le)?,
                    RecordOp::And,
                )?;
                dynamic_count = Some(self.checked_capture(count, slot.when.clone(), valid)?);
            }
        }

        let mut active = slot.when.clone();
        for index in 0..limit {
            let item = Scope {
                index: Some(Term::Integer(index)),
                ..scope.clone()
            };
            let path = format!("{}[{index}]", slot.path);
            let mut when = if let Some(count) = &dynamic_count {
                Some(and(
                    slot.when.clone(),
                    combine(count.clone(), single(Term::Integer(index)), RecordOp::Gt)?,
                )?)
            } else if mode == "eos" {
                Some(and(slot.when.clone(), position_test(RecordOp::Lt)?)?)
            } else {
                active.clone()
            };
            if mode == "eos" && node["type"].as_hash().is_some() {
                // The winning branch advances _io.pos. The other cases must
                // test the original iteration guard, including its EOF test.
                when = when
                    .map(|expr| self.capture("if", expr, None))
                    .transpose()?;
            }
            self.field(
                &item,
                node,
                Slot {
                    name: format!("{}_{index}", slot.name),
                    path: path.clone(),
                    when,
                    is_row: false,
                },
            )?;
            if mode == "until" {
                let done = self.expr(&item, &node["repeat-until"], Usage::Until(&path))?;
                if index + 1 == limit {
                    self.checked_capture(
                        done,
                        active.take(),
                        single(Term::Op(RecordOp::Current.into())),
                    )?;
                } else {
                    let more =
                        combine(done, single(Term::Op(RecordOp::False.into())), RecordOp::Eq)?;
                    active = Some(self.capture("more", and(active.take(), more)?, None)?);
                }
            }
        }
        if mode == "eos" {
            ensure!(
                self.out[..first]
                    .iter()
                    .rev()
                    .find(|f| f.kind() != Kind::Value)
                    .is_none_or(|f| f.bits.is_multiple_of(8))
                    && self.out[first..].iter().all(|f| f.bits.is_multiple_of(8)),
                "nested repeat: eos requires byte-aligned fields"
            );
            self.checked_capture(
                position_test(RecordOp::Eq)?,
                slot.when,
                single(Term::Op(RecordOp::Current.into())),
            )?;
        }
        Ok(())
    }

    fn checked_capture(
        &mut self,
        value: RecordExpr,
        when: Option<RecordExpr>,
        valid: RecordExpr,
    ) -> Result<RecordExpr> {
        let index = self.push(
            None,
            RecordField {
                name: format!("_repeat_{}", self.out.len()),
                kind: Kind::Value.into(),
                hidden: true,
                when,
                value: Some(value),
                valid: Some(valid),
                ..Default::default()
            },
        )?;
        Ok(single(Term::Field(index)))
    }
}
