/-
Independent unbudgeted reference semantics for the L2S1 model.
Only successful bounded runs are related to the reference; rejection timing and
partial internally buffered rows are deliberately not observable results.
-/

import SubstraitL2Core

namespace SubstraitL2Core

def referenceEval (row : Row) : Expr → Except Error Value
  | .typedNull _ => .ok .null
  | .literal .null => .error .typeError
  | .literal value => .ok value
  | .field index => match row[index]? with
      | some value => .ok value
      | none => .error .missingField
  | .castI32ToI64 input _ => do
      let value ← referenceEval row input
      match value with
      | .null => .ok .null
      | .int32 value => .ok (.int64 (Int64.ofInt value.toInt))
      | _ => .error .typeError
  | .ite condition thenBranch elseBranch => do
      let test ← referenceEval row condition
      match test with
      | .bool true => referenceEval row thenBranch
      | .bool false | .null => referenceEval row elseBranch
      | _ => .error .typeError
  | .arith op lhs rhs => do
      let a ← referenceEval row lhs
      let b ← referenceEval row rhs
      arithmetic op a b
  | .compare op lhs rhs => do
      let a ← referenceEval row lhs
      let b ← referenceEval row rhs
      comparison op a b
  | .not input => do logicalNot (← referenceEval row input)
  | .and lhs rhs => do
      let a ← referenceEval row lhs
      match a with
      | .bool false => .ok (.bool false)
      | .bool true => logicalAndAfterTrue (← referenceEval row rhs)
      | .null => logicalAndAfterNull (← referenceEval row rhs)
      | _ => .error .typeError
  | .or lhs rhs => do
      let a ← referenceEval row lhs
      match a with
      | .bool true => .ok (.bool true)
      | .bool false => logicalOrAfterFalse (← referenceEval row rhs)
      | .null => logicalOrAfterNull (← referenceEval row rhs)
      | _ => .error .typeError
  | .isNull input => do
      let value ← referenceEval row input
      .ok (.bool (value == .null))
  | .isNotNull input => do
      let value ← referenceEval row input
      .ok (.bool (value != .null))

def referenceEvalRow (row : Row) : ExprRow → Except Error Row
  | [] => .ok []
  | expr :: rest => do
      let value ← referenceEval row expr
      let values ← referenceEvalRow row rest
      .ok (value :: values)

def referenceVirtual : List ExprRow → Except Error (List Row)
  | [] => .ok []
  | exprs :: rest => do
      let row ← referenceEvalRow [] exprs
      let rows ← referenceVirtual rest
      .ok (row :: rows)

def referenceFilter (condition : Expr) : List Row → Except Error (List Row)
  | [] => .ok []
  | row :: rest => do
      let test ← referenceEval row condition
      let rows ← referenceFilter condition rest
      .ok (if strictTrue test then row :: rows else rows)

def referenceProjections (row : Row) : List Projection → Except Error Row
  | [] => .ok []
  | field :: rest => do
      let value ← referenceEval row field.expr
      let values ← referenceProjections row rest
      .ok (value :: values)

def referenceProject (emit : List Projection) : List Row → Except Error (List Row)
  | [] => .ok []
  | row :: rest => do
      let output ← referenceProjections row emit
      let rows ← referenceProject emit rest
      .ok (output :: rows)

def referenceRelation : Relation → Except Error (List Row)
  | .virtualTable _ rows => referenceVirtual rows
  | .filter condition input => do
      let rows ← referenceRelation input
      referenceFilter condition rows
  | .project emit input => do
      let rows ← referenceRelation input
      referenceProject emit rows

def referenceProgram (p : Program) : Except Error (List Row) :=
  if validateProgram p then referenceRelation p.relation else .error .invalidProgram

theorem referenceEval_eq_eval (row : Row) (expr : Expr) :
    referenceEval row expr = eval row expr := by
  induction expr generalizing row with
  | typedNull ty => rfl
  | literal value => cases value <;> rfl
  | field index => rfl
  | castI32ToI64 input _nullable ih =>
      simp only [referenceEval, eval, bind, Except.bind, ih]
      rfl
  | ite condition thenBranch elseBranch ihCondition ihThen ihElse =>
      simp only [referenceEval, eval, bind, Except.bind, ihCondition, ihThen, ihElse]
      rfl
  | arith op lhs rhs ihLhs ihRhs =>
      simp only [referenceEval, eval, bind, Except.bind, ihLhs, ihRhs]
  | compare op lhs rhs ihLhs ihRhs =>
      simp only [referenceEval, eval, bind, Except.bind, ihLhs, ihRhs]
  | not input ih => simp only [referenceEval, eval, bind, Except.bind, ih]
  | and lhs rhs ihLhs ihRhs =>
      simp only [referenceEval, eval, bind, Except.bind, ihLhs, ihRhs]
      rfl
  | or lhs rhs ihLhs ihRhs =>
      simp only [referenceEval, eval, bind, Except.bind, ihLhs, ihRhs]
      rfl
  | isNull input ih => simp only [referenceEval, eval, bind, Except.bind, ih]
  | isNotNull input ih => simp only [referenceEval, eval, bind, Except.bind, ih]

theorem evalCharged_reference {limit : Nat} {expr : Expr} {row : Row} {used : Nat}
    {result : Value × Nat} (h : evalCharged limit expr row used = .ok result) :
    referenceEval row expr = .ok result.1 := by
  unfold evalCharged at h
  simp only [bind, Except.bind] at h
  split at h
  · contradiction
  next next hCharge =>
    split at h
    · contradiction
    · cases h
      rw [referenceEval_eq_eval]
      assumption

theorem evalRowCharged_reference {limit : Nat} {row : Row} {used : Nat}
    {exprs : ExprRow} {result : Row × Nat}
    (h : evalRowCharged limit row exprs used = .ok result) :
    referenceEvalRow row exprs = .ok result.1 := by
  induction exprs generalizing used result with
  | nil => simp [evalRowCharged] at h; cases h; rfl
  | cons expr rest ih =>
      simp only [evalRowCharged, bind, Except.bind] at h
      split at h
      · contradiction
      next valueNext hValue =>
        split at h
        · contradiction
        next restNext hRest =>
          have hValueRef := evalCharged_reference hValue
          have hRestRef := ih hRest
          cases h
          simp [referenceEvalRow, hValueRef, hRestRef, bind, Except.bind]

theorem execVirtual_reference {limit : Nat} {used : Nat}
    {exprRows : List ExprRow} {result : List Row × Nat}
    (h : execVirtual limit exprRows used = .ok result) :
    referenceVirtual exprRows = .ok result.1 := by
  induction exprRows generalizing used result with
  | nil => simp [execVirtual] at h; cases h; rfl
  | cons exprs rest ih =>
      simp only [execVirtual, bind, Except.bind] at h
      split at h
      · contradiction
      next next hCharge =>
        split at h
        · contradiction
        next rowNext hRow =>
          split at h
          · contradiction
          next restNext hRest =>
            have hRowRef := evalRowCharged_reference hRow
            have hRestRef := ih hRest
            cases h
            simp [referenceVirtual, hRowRef, hRestRef, bind, Except.bind]

theorem execFilter_reference {limit : Nat} {condition : Expr} {used : Nat}
    {input : List Row} {result : List Row × Nat}
    (h : execFilter limit condition input used = .ok result) :
    referenceFilter condition input = .ok result.1 := by
  induction input generalizing used result with
  | nil => simp [execFilter] at h; cases h; rfl
  | cons row rest ih =>
      simp only [execFilter, bind, Except.bind] at h
      split at h
      · contradiction
      next next hCharge =>
        split at h
        · contradiction
        next testNext hTest =>
          split at h
          · contradiction
          next restNext hRest =>
            have hTestRef := evalCharged_reference hTest
            have hRestRef := ih hRest
            cases h
            simp [referenceFilter, hTestRef, hRestRef, bind, Except.bind]

theorem evalProjections_reference {limit : Nat} {row : Row} {used : Nat}
    {emit : List Projection} {result : Row × Nat}
    (h : evalProjections limit row emit used = .ok result) :
    referenceProjections row emit = .ok result.1 := by
  induction emit generalizing used result with
  | nil => simp [evalProjections] at h; cases h; rfl
  | cons field rest ih =>
      simp only [evalProjections, bind, Except.bind] at h
      split at h
      · contradiction
      next valueNext hValue =>
        split at h
        · contradiction
        next restNext hRest =>
          have hValueRef := evalCharged_reference hValue
          have hRestRef := ih hRest
          cases h
          simp [referenceProjections, hValueRef, hRestRef, bind, Except.bind]

theorem execProject_reference {limit : Nat} {emit : List Projection} {used : Nat}
    {input : List Row} {result : List Row × Nat}
    (h : execProject limit emit input used = .ok result) :
    referenceProject emit input = .ok result.1 := by
  induction input generalizing used result with
  | nil => simp [execProject] at h; cases h; rfl
  | cons row rest ih =>
      simp only [execProject, bind, Except.bind] at h
      split at h
      · contradiction
      next next hCharge =>
        split at h
        · contradiction
        next outputNext hOutput =>
          split at h
          · contradiction
          next restNext hRest =>
            have hOutputRef := evalProjections_reference hOutput
            have hRestRef := ih hRest
            cases h
            simp [referenceProject, hOutputRef, hRestRef, bind, Except.bind]

theorem execRelation_reference {limit : Nat} {used : Nat} {relation : Relation}
    {result : List Row × Nat} (h : execRelation limit relation used = .ok result) :
    referenceRelation relation = .ok result.1 := by
  induction relation generalizing used result with
  | virtualTable schema rows => exact execVirtual_reference h
  | filter condition input ih =>
      simp only [execRelation, bind, Except.bind] at h
      split at h
      · contradiction
      next inputResult hInput =>
        have hInputRef := ih hInput
        have hFilterRef := execFilter_reference h
        simp [referenceRelation, hInputRef, hFilterRef, bind, Except.bind]
  | project emit input ih =>
      simp only [execRelation, bind, Except.bind] at h
      split at h
      · contradiction
      next inputResult hInput =>
        have hInputRef := ih hInput
        have hProjectRef := execProject_reference h
        simp [referenceRelation, hInputRef, hProjectRef, bind, Except.bind]

theorem verified_reference_equivalence (p : Program) (hVerified : Verified p)
    (hSuccess : Successful (execProgram p)) :
    referenceProgram p = .ok (execProgram p).rows := by
  obtain ⟨rows, steps, hRun, hCells, hRows, hExec⟩ := successful_run p hSuccess
  rw [hExec]
  simp only
  unfold referenceProgram
  rw [if_pos (show validateProgram p = true from hVerified)]
  exact execRelation_reference hRun

def requiredNullProgram : Program :=
  { relation := .virtualTable [⟨"required", .int32, false⟩] [[.typedNull .int32]]
    maxSteps := 1
    maxCells := 1 }

example : validateProgram requiredNullProgram = false := by
  native_decide

def shortCircuitProgram : Program :=
  { relation := .project
      [⟨"answer", .and (.literal (.bool false))
        (.compare .eq
          (.arith .add (.literal (.int32 (Int32.ofInt 2147483647)))
            (.literal (.int32 (Int32.ofInt 1))))
          (.literal (.int32 (Int32.ofInt 0))))⟩]
      (.virtualTable [⟨"unit", .bool, false⟩] [[.literal (.bool true)]])
    maxSteps := 10
    maxCells := 1 }

example : (execProgram shortCircuitProgram).rows = [[.bool false]] := by
  native_decide

def requiredToNullableCastProgram : Program :=
  { relation := .project
      [⟨"answer", .castI32ToI64 (.field 0) true⟩]
      (.virtualTable [⟨"input", .int32, false⟩]
        [[.literal (.int32 (Int32.ofInt 42))]])
    maxSteps := 10
    maxCells := 1 }

example : validateProgram requiredToNullableCastProgram = true := by
  native_decide

example : outputSchema requiredToNullableCastProgram = [⟨"answer", .int64, true⟩] := by
  native_decide

def nullableToRequiredCastProgram : Program :=
  { relation := .project
      [⟨"answer", .castI32ToI64 (.field 0) false⟩]
      (.virtualTable [⟨"input", .int32, true⟩]
        [[.literal (.int32 (Int32.ofInt 42))]])
    maxSteps := 10
    maxCells := 1 }

example : validateProgram nullableToRequiredCastProgram = false := by
  native_decide

def mixedNullableIteProgram : Program :=
  { relation := .project
      [⟨"answer", .ite (.literal (.bool true)) (.field 0)
        (.literal (.int32 (Int32.ofInt 0)))⟩]
      (.virtualTable [⟨"input", .int32, true⟩] [[.typedNull .int32]])
    maxSteps := 10
    maxCells := 1 }

example : validateProgram mixedNullableIteProgram = false := by
  native_decide

#print axioms verified_program_safe
#print axioms successful_static_step_bound
#print axioms successful_static_cell_bound
#print axioms verified_reference_equivalence

end SubstraitL2Core
