/-
A bounded, executable model of the L2S1 VirtualTable/Filter/Project slice.
The proof subject is this model, not Protobuf decoding or native execution.
-/

namespace SubstraitL2Core

inductive Ty where
  | bool
  | int32
  | int64
deriving Repr, DecidableEq

structure Field where
  name : String
  ty : Ty
  nullable : Bool
deriving Repr, DecidableEq

abbrev Schema := List Field

inductive Value where
  | null
  | bool (value : Bool)
  | int32 (value : Int32)
  | int64 (value : Int64)
deriving Repr, DecidableEq

abbrev Row := List Value

inductive ArithOp where
  | add
  | sub
  | mul
deriving Repr, DecidableEq

inductive CompareOp where
  | eq
  | ne
  | lt
  | le
  | gt
  | ge
deriving Repr, DecidableEq

inductive Expr where
  | typedNull (ty : Ty)
  | literal (value : Value)
  | field (index : Nat)
  | castI32ToI64 (input : Expr) (nullable : Bool)
  | ite (condition thenBranch elseBranch : Expr)
  | arith (op : ArithOp) (lhs rhs : Expr)
  | compare (op : CompareOp) (lhs rhs : Expr)
  | not (input : Expr)
  | and (lhs rhs : Expr)
  | or (lhs rhs : Expr)
  | isNull (input : Expr)
  | isNotNull (input : Expr)
deriving Repr, DecidableEq

structure Projection where
  name : String
  expr : Expr
deriving Repr, DecidableEq

abbrev ExprRow := List Expr

inductive Relation where
  | virtualTable (schema : Schema) (rows : List ExprRow)
  | filter (condition : Expr) (input : Relation)
  | project (emit : List Projection) (input : Relation)
deriving Repr, DecidableEq

structure Program where
  relation : Relation
  maxSteps : Nat
  maxCells : Nat
deriving Repr, DecidableEq

inductive Error where
  | invalidProgram
  | missingField
  | typeError
  | overflow
  | stepBudget
  | outputCellBudget
  | invalidOutput
deriving Repr, DecidableEq

structure TypeInfo where
  ty : Ty
  nullable : Bool
deriving Repr, DecidableEq

def valueTy? : Value → Option Ty
  | .null => none
  | .bool _ => some .bool
  | .int32 _ => some .int32
  | .int64 _ => some .int64

def numericTy : Ty → Bool
  | .int32 | .int64 => true
  | .bool => false

def inferExpr? (schema : Schema) : Expr → Option TypeInfo
  | .typedNull ty => some ⟨ty, true⟩
  | .literal value => (valueTy? value).map fun ty => ⟨ty, false⟩
  | .field index => (schema[index]?).map fun field => ⟨field.ty, field.nullable⟩
  | .castI32ToI64 input nullable => do
      let info ← inferExpr? schema input
      if info.ty == .int32 && (nullable || !info.nullable) then
        some ⟨.int64, nullable⟩
      else none
  | .ite condition thenBranch elseBranch => do
      let conditionInfo ← inferExpr? schema condition
      let thenInfo ← inferExpr? schema thenBranch
      let elseInfo ← inferExpr? schema elseBranch
      if conditionInfo.ty == .bool && thenInfo == elseInfo then
        some thenInfo
      else none
  | .arith _ lhs rhs => do
      let lhsInfo ← inferExpr? schema lhs
      let rhsInfo ← inferExpr? schema rhs
      if numericTy lhsInfo.ty && lhsInfo.ty == rhsInfo.ty then
        some ⟨lhsInfo.ty, lhsInfo.nullable || rhsInfo.nullable⟩
      else none
  | .compare _ lhs rhs => do
      let lhsInfo ← inferExpr? schema lhs
      let rhsInfo ← inferExpr? schema rhs
      if lhsInfo.ty == rhsInfo.ty then
        some ⟨.bool, lhsInfo.nullable || rhsInfo.nullable⟩
      else none
  | .not input => do
      let info ← inferExpr? schema input
      if info.ty == .bool then some ⟨.bool, info.nullable⟩ else none
  | .and lhs rhs | .or lhs rhs => do
      let lhsInfo ← inferExpr? schema lhs
      let rhsInfo ← inferExpr? schema rhs
      if lhsInfo.ty == .bool && rhsInfo.ty == .bool then
        some ⟨.bool, lhsInfo.nullable || rhsInfo.nullable⟩
      else none
  | .isNull input | .isNotNull input => do
      let _ ← inferExpr? schema input
      some ⟨.bool, false⟩

def acceptsInfo (expected : Field) (actual : TypeInfo) : Bool :=
  expected.ty == actual.ty && (expected.nullable || !actual.nullable)

def validExprRow (schema : Schema) (exprs : ExprRow) : Bool :=
  exprs.length == schema.length &&
    (exprs.zip schema).all fun entry => match inferExpr? [] entry.1 with
      | some info => acceptsInfo entry.2 info
      | none => false

def inferSchema? : Relation → Option Schema
  | .virtualTable schema rows =>
      if rows.all (validExprRow schema) then some schema else none
  | .filter condition input => do
      let schema ← inferSchema? input
      let conditionInfo ← inferExpr? schema condition
      if conditionInfo.ty == .bool then some schema else none
  | .project emit input => do
      let schema ← inferSchema? input
      (emit.mapM fun field => (inferExpr? schema field.expr).map fun info =>
        ⟨field.name, info.ty, info.nullable⟩ : Option Schema)

def validateProgram (p : Program) : Bool :=
  (inferSchema? p.relation).isSome

def Verified (p : Program) : Prop :=
  validateProgram p = true

def outputSchema (p : Program) : Schema :=
  (inferSchema? p.relation).getD []

def exprSteps : Expr → Nat
  | .typedNull _ | .literal _ | .field _ => 1
  | .castI32ToI64 input _ => exprSteps input + 1
  | .ite condition thenBranch elseBranch =>
      exprSteps condition + exprSteps thenBranch + exprSteps elseBranch + 1
  | .arith _ lhs rhs | .compare _ lhs rhs | .and lhs rhs | .or lhs rhs =>
      exprSteps lhs + exprSteps rhs + 1
  | .not input | .isNull input | .isNotNull input => exprSteps input + 1

def exprRowSteps (exprs : ExprRow) : Nat :=
  (exprs.map exprSteps).sum

def projectionSteps (emit : List Projection) : Nat :=
  (emit.map fun field => exprSteps field.expr).sum

def sourceRows : Relation → Nat
  | .virtualTable _ rows => rows.length
  | .filter _ input | .project _ input => sourceRows input

def relationStepBound : Relation → Nat
  | .virtualTable _ rows =>
      (rows.map fun row => 1 + exprRowSteps row).sum
  | .filter condition input =>
      relationStepBound input + sourceRows input * (1 + exprSteps condition)
  | .project emit input =>
      relationStepBound input + sourceRows input * (1 + projectionSteps emit)

def staticStepBound (p : Program) : Nat :=
  relationStepBound p.relation

def staticCellBound (p : Program) : Nat :=
  sourceRows p.relation * (outputSchema p).length

def checkedInt32 (value : Int) : Option Int32 :=
  if -2147483648 ≤ value ∧ value ≤ 2147483647 then some (Int32.ofInt value) else none

def checkedInt64 (value : Int) : Option Int64 :=
  if -9223372036854775808 ≤ value ∧ value ≤ 9223372036854775807 then
    some (Int64.ofInt value)
  else none

def arithmetic (op : ArithOp) (lhs rhs : Value) : Except Error Value :=
  match lhs, rhs with
  | .null, _ | _, .null => .ok .null
  | .int32 a, .int32 b =>
      let result := match op with
        | .add => a.toInt + b.toInt
        | .sub => a.toInt - b.toInt
        | .mul => a.toInt * b.toInt
      match checkedInt32 result with
      | some value => .ok (.int32 value)
      | none => .error .overflow
  | .int64 a, .int64 b =>
      let result := match op with
        | .add => a.toInt + b.toInt
        | .sub => a.toInt - b.toInt
        | .mul => a.toInt * b.toInt
      match checkedInt64 result with
      | some value => .ok (.int64 value)
      | none => .error .overflow
  | _, _ => .error .typeError

def comparison (op : CompareOp) (lhs rhs : Value) : Except Error Value :=
  match lhs, rhs with
  | .null, _ | _, .null => .ok .null
  | .int32 a, .int32 b =>
      let result := match op with
        | .eq => decide (a = b)
        | .ne => decide (a ≠ b)
        | .lt => decide (a.toInt < b.toInt)
        | .le => decide (a.toInt ≤ b.toInt)
        | .gt => decide (a.toInt > b.toInt)
        | .ge => decide (a.toInt ≥ b.toInt)
      .ok (.bool result)
  | .int64 a, .int64 b =>
      let result := match op with
        | .eq => decide (a = b)
        | .ne => decide (a ≠ b)
        | .lt => decide (a.toInt < b.toInt)
        | .le => decide (a.toInt ≤ b.toInt)
        | .gt => decide (a.toInt > b.toInt)
        | .ge => decide (a.toInt ≥ b.toInt)
      .ok (.bool result)
  | .bool a, .bool b =>
      let result := match op with
        | .eq => decide (a = b)
        | .ne => decide (a ≠ b)
        | .lt => decide (!a && b)
        | .le => decide (!a || b)
        | .gt => decide (a && !b)
        | .ge => decide (a || !b)
      .ok (.bool result)
  | _, _ => .error .typeError

def logicalNot : Value → Except Error Value
  | .null => .ok .null
  | .bool value => .ok (.bool !value)
  | _ => .error .typeError

def logicalAndAfterTrue : Value → Except Error Value
  | .null => .ok .null
  | .bool value => .ok (.bool value)
  | _ => .error .typeError

def logicalAndAfterNull : Value → Except Error Value
  | .null => .ok .null
  | .bool false => .ok (.bool false)
  | .bool true => .ok .null
  | _ => .error .typeError

def logicalOrAfterFalse : Value → Except Error Value
  | .null => .ok .null
  | .bool value => .ok (.bool value)
  | _ => .error .typeError

def logicalOrAfterNull : Value → Except Error Value
  | .null => .ok .null
  | .bool false => .ok .null
  | .bool true => .ok (.bool true)
  | _ => .error .typeError

def eval (row : Row) : Expr → Except Error Value
  | .typedNull _ => .ok .null
  | .literal .null => .error .typeError
  | .literal value => .ok value
  | .field index => match row[index]? with
      | some value => .ok value
      | none => .error .missingField
  | .castI32ToI64 input _ => do
      let value ← eval row input
      match value with
      | .null => .ok .null
      | .int32 value => .ok (.int64 (Int64.ofInt value.toInt))
      | _ => .error .typeError
  | .ite condition thenBranch elseBranch => do
      let test ← eval row condition
      match test with
      | .bool true => eval row thenBranch
      | .bool false | .null => eval row elseBranch
      | _ => .error .typeError
  | .arith op lhs rhs => do
      let a ← eval row lhs
      let b ← eval row rhs
      arithmetic op a b
  | .compare op lhs rhs => do
      let a ← eval row lhs
      let b ← eval row rhs
      comparison op a b
  | .not input => do logicalNot (← eval row input)
  | .and lhs rhs => do
      let a ← eval row lhs
      match a with
      | .bool false => .ok (.bool false)
      | .bool true => logicalAndAfterTrue (← eval row rhs)
      | .null => logicalAndAfterNull (← eval row rhs)
      | _ => .error .typeError
  | .or lhs rhs => do
      let a ← eval row lhs
      match a with
      | .bool true => .ok (.bool true)
      | .bool false => logicalOrAfterFalse (← eval row rhs)
      | .null => logicalOrAfterNull (← eval row rhs)
      | _ => .error .typeError
  | .isNull input => do
      let value ← eval row input
      .ok (.bool (value == .null))
  | .isNotNull input => do
      let value ← eval row input
      .ok (.bool (value != .null))

def charge (amount limit used : Nat) : Except Error Nat :=
  if used + amount ≤ limit then .ok (used + amount) else .error .stepBudget

theorem charge_success (amount limit used next : Nat)
    (h : charge amount limit used = .ok next) :
    next = used + amount ∧ next ≤ limit := by
  unfold charge at h
  split at h
  · cases h
    exact ⟨rfl, by assumption⟩
  · contradiction

def evalCharged (limit : Nat) (expr : Expr) (row : Row) (used : Nat) :
    Except Error (Value × Nat) := do
  let next ← charge (exprSteps expr) limit used
  let value ← eval row expr
  .ok (value, next)

def evalRowCharged (limit : Nat) (row : Row) : ExprRow → Nat → Except Error (Row × Nat)
  | [], used => .ok ([], used)
  | expr :: rest, used => do
      let (value, next) ← evalCharged limit expr row used
      let (values, final) ← evalRowCharged limit row rest next
      .ok (value :: values, final)

def execVirtual (limit : Nat) : List ExprRow → Nat → Except Error (List Row × Nat)
  | [], used => .ok ([], used)
  | exprs :: rest, used => do
      let next ← charge 1 limit used
      let (row, afterRow) ← evalRowCharged limit [] exprs next
      let (rows, final) ← execVirtual limit rest afterRow
      .ok (row :: rows, final)

def strictTrue : Value → Bool
  | .bool true => true
  | _ => false

def execFilter (limit : Nat) (condition : Expr) : List Row → Nat → Except Error (List Row × Nat)
  | [], used => .ok ([], used)
  | row :: rest, used => do
      let next ← charge 1 limit used
      let (test, afterTest) ← evalCharged limit condition row next
      let (rows, final) ← execFilter limit condition rest afterTest
      .ok (if strictTrue test then row :: rows else rows, final)

def evalProjections (limit : Nat) (row : Row) :
    List Projection → Nat → Except Error (Row × Nat)
  | [], used => .ok ([], used)
  | field :: rest, used => do
      let (value, next) ← evalCharged limit field.expr row used
      let (values, final) ← evalProjections limit row rest next
      .ok (value :: values, final)

def execProject (limit : Nat) (emit : List Projection) :
    List Row → Nat → Except Error (List Row × Nat)
  | [], used => .ok ([], used)
  | row :: rest, used => do
      let next ← charge 1 limit used
      let (output, afterOutput) ← evalProjections limit row emit next
      let (rows, final) ← execProject limit emit rest afterOutput
      .ok (output :: rows, final)

def execRelation (limit : Nat) : Relation → Nat → Except Error (List Row × Nat)
  | .virtualTable _ rows, used => execVirtual limit rows used
  | .filter condition input, used => do
      let (rows, next) ← execRelation limit input used
      execFilter limit condition rows next
  | .project emit input, used => do
      let (rows, next) ← execRelation limit input used
      execProject limit emit rows next

def cellMatches (field : Field) : Value → Bool
  | .null => field.nullable
  | .bool _ => field.ty == .bool
  | .int32 _ => field.ty == .int32
  | .int64 _ => field.ty == .int64

def CellMatches (field : Field) (value : Value) : Prop :=
  match value with
  | .null => field.nullable = true
  | .bool _ => field.ty = .bool
  | .int32 _ => field.ty = .int32
  | .int64 _ => field.ty = .int64

inductive RowMatches : Schema → Row → Prop where
  | nil : RowMatches [] []
  | cons {field : Field} {value : Value} {schema : Schema} {row : Row} :
      CellMatches field value → RowMatches schema row →
      RowMatches (field :: schema) (value :: row)

def rowMatches (schema : Schema) (row : Row) : Bool :=
  schema.length == row.length &&
    (schema.zip row).all fun entry => cellMatches entry.1 entry.2

theorem cellMatches_sound (field : Field) (value : Value) :
    cellMatches field value = true → CellMatches field value := by
  cases value <;> simp [cellMatches, CellMatches]

theorem rowMatches_sound (schema : Schema) (row : Row) :
    rowMatches schema row = true → RowMatches schema row := by
  induction schema generalizing row with
  | nil =>
      cases row with
      | nil => intro; exact RowMatches.nil
      | cons => simp [rowMatches]
  | cons field fields ih =>
      cases row with
      | nil => simp [rowMatches]
      | cons value values =>
          simp only [rowMatches, List.length_cons, List.zip_cons_cons,
            List.all_cons, Bool.and_eq_true]
          intro h
          have hLenEq : fields.length + 1 = values.length + 1 := of_decide_eq_true h.1
          have hLen : fields.length = values.length := Nat.add_right_cancel hLenEq
          exact RowMatches.cons (cellMatches_sound _ _ h.2.1)
            (ih values (by simp [rowMatches, hLen, h.2.2]))

structure Execution where
  status : Except Error Unit
  schema : Schema
  rows : List Row := []
  steps : Nat := 0
  cells : Nat := 0
deriving Repr

def execProgram (p : Program) : Execution :=
  if validateProgram p then
    match execRelation p.maxSteps p.relation 0 with
    | .error error => { status := .error error, schema := outputSchema p }
    | .ok (rows, steps) =>
        let cells := (rows.map List.length).sum
        if cells ≤ p.maxCells then
          if rows.all (rowMatches (outputSchema p)) then
            { status := .ok (), schema := outputSchema p, rows := rows,
              steps := steps, cells := cells }
          else
            { status := .error .invalidOutput, schema := outputSchema p }
        else
          { status := .error .outputCellBudget, schema := outputSchema p }
  else
    { status := .error .invalidProgram, schema := outputSchema p }

def Successful (execution : Execution) : Prop :=
  execution.status = .ok ()

theorem evalCharged_bounded {limit : Nat} {expr : Expr} {row : Row} {used : Nat}
    {result : Value × Nat} (h : evalCharged limit expr row used = .ok result) :
    result.2 ≤ limit := by
  unfold evalCharged at h
  simp only [bind, Except.bind] at h
  split at h
  · contradiction
  next next hCharge =>
    split at h
    · contradiction
    · cases h
      exact (charge_success _ _ _ _ hCharge).2

theorem evalRowCharged_bounded {limit : Nat} {row : Row} {used : Nat}
    {exprs : ExprRow} {result : Row × Nat} (hUsed : used ≤ limit)
    (h : evalRowCharged limit row exprs used = .ok result) : result.2 ≤ limit := by
  induction exprs generalizing used result with
  | nil => simp [evalRowCharged] at h; cases h; exact hUsed
  | cons expr rest ih =>
      simp only [evalRowCharged, bind, Except.bind] at h
      split at h
      · contradiction
      next valueNext hValue =>
        split at h
        · contradiction
        next restNext hRest =>
          cases h
          exact ih (result := restNext) (evalCharged_bounded hValue) hRest

theorem execVirtual_bounded {limit : Nat} {used : Nat}
    {exprRows : List ExprRow} {result : List Row × Nat} (hUsed : used ≤ limit)
    (h : execVirtual limit exprRows used = .ok result) : result.2 ≤ limit := by
  induction exprRows generalizing used result with
  | nil => simp [execVirtual] at h; cases h; exact hUsed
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
            cases h
            exact ih (result := restNext)
              (evalRowCharged_bounded (charge_success _ _ _ _ hCharge).2 hRow) hRest

theorem execFilter_bounded {limit : Nat} {condition : Expr} {used : Nat}
    {input : List Row} {result : List Row × Nat} (hUsed : used ≤ limit)
    (h : execFilter limit condition input used = .ok result) : result.2 ≤ limit := by
  induction input generalizing used result with
  | nil => simp [execFilter] at h; cases h; exact hUsed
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
            cases h
            exact ih (result := restNext) (evalCharged_bounded hTest) hRest

theorem evalProjections_bounded {limit : Nat} {row : Row} {used : Nat}
    {emit : List Projection} {result : Row × Nat} (hUsed : used ≤ limit)
    (h : evalProjections limit row emit used = .ok result) : result.2 ≤ limit := by
  induction emit generalizing used result with
  | nil => simp [evalProjections] at h; cases h; exact hUsed
  | cons field rest ih =>
      simp only [evalProjections, bind, Except.bind] at h
      split at h
      · contradiction
      next valueNext hValue =>
        split at h
        · contradiction
        next restNext hRest =>
          cases h
          exact ih (result := restNext) (evalCharged_bounded hValue) hRest

theorem execProject_bounded {limit : Nat} {emit : List Projection} {used : Nat}
    {input : List Row} {result : List Row × Nat} (hUsed : used ≤ limit)
    (h : execProject limit emit input used = .ok result) : result.2 ≤ limit := by
  induction input generalizing used result with
  | nil => simp [execProject] at h; cases h; exact hUsed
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
            cases h
            exact ih (result := restNext)
              (evalProjections_bounded (charge_success _ _ _ _ hCharge).2 hOutput) hRest

theorem execRelation_bounded {limit : Nat} {used : Nat} {relation : Relation}
    {result : List Row × Nat} (hUsed : used ≤ limit)
    (h : execRelation limit relation used = .ok result) : result.2 ≤ limit := by
  induction relation generalizing used result with
  | virtualTable schema rows => exact execVirtual_bounded hUsed h
  | filter condition input ih =>
      simp only [execRelation, bind, Except.bind] at h
      split at h
      · contradiction
      next inputResult hInput =>
        exact execFilter_bounded (ih hUsed hInput) h
  | project emit input ih =>
      simp only [execRelation, bind, Except.bind] at h
      split at h
      · contradiction
      next inputResult hInput =>
        exact execProject_bounded (ih hUsed hInput) h

theorem evalCharged_steps {limit : Nat} {expr : Expr} {row : Row} {used : Nat}
    {result : Value × Nat} (h : evalCharged limit expr row used = .ok result) :
    result.2 = used + exprSteps expr := by
  unfold evalCharged at h
  simp only [bind, Except.bind] at h
  split at h
  · contradiction
  next next hCharge =>
    split at h
    · contradiction
    · cases h
      exact (charge_success _ _ _ _ hCharge).1

theorem evalRowCharged_steps {limit : Nat} {row : Row} {used : Nat}
    {exprs : ExprRow} {result : Row × Nat}
    (h : evalRowCharged limit row exprs used = .ok result) :
    result.2 = used + exprRowSteps exprs := by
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
          have hFirst := evalCharged_steps hValue
          have hRestCost := ih hRest
          cases h
          simp only [exprRowSteps, List.map_cons, List.sum_cons] at hRestCost ⊢
          omega

theorem execVirtual_steps {limit : Nat} {used : Nat}
    {exprRows : List ExprRow} {result : List Row × Nat}
    (h : execVirtual limit exprRows used = .ok result) :
    result.2 = used + (exprRows.map fun row => 1 + exprRowSteps row).sum ∧
    result.1.length = exprRows.length := by
  induction exprRows generalizing used result with
  | nil => simp [execVirtual] at h; cases h; simp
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
            have hOne := (charge_success _ _ _ _ hCharge).1
            have hRowCost := evalRowCharged_steps hRow
            have hRestCost := ih hRest
            cases h
            simp only [List.map_cons, List.sum_cons, List.length_cons]
            omega

theorem execFilter_steps {limit : Nat} {condition : Expr} {used : Nat}
    {input : List Row} {result : List Row × Nat}
    (h : execFilter limit condition input used = .ok result) :
    result.2 ≤ used + input.length * (1 + exprSteps condition) ∧
    result.1.length ≤ input.length := by
  induction input generalizing used result with
  | nil => simp [execFilter] at h; cases h; simp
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
            have hOne := (charge_success _ _ _ _ hCharge).1
            have hTestCost := evalCharged_steps hTest
            have hRestCost := ih hRest
            cases h
            by_cases hTrue : strictTrue testNext.fst
            · simp [hTrue, List.length_cons, Nat.succ_mul]
              omega
            · simp [hTrue, Nat.succ_mul]
              omega

theorem evalProjections_steps {limit : Nat} {row : Row} {used : Nat}
    {emit : List Projection} {result : Row × Nat}
    (h : evalProjections limit row emit used = .ok result) :
    result.2 = used + projectionSteps emit := by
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
          have hFirst := evalCharged_steps hValue
          have hRestCost := ih hRest
          cases h
          simp only [projectionSteps, List.map_cons, List.sum_cons] at hRestCost ⊢
          omega

theorem execProject_steps {limit : Nat} {emit : List Projection} {used : Nat}
    {input : List Row} {result : List Row × Nat}
    (h : execProject limit emit input used = .ok result) :
    result.2 = used + input.length * (1 + projectionSteps emit) ∧
    result.1.length = input.length := by
  induction input generalizing used result with
  | nil => simp [execProject] at h; cases h; simp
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
            have hOne := (charge_success _ _ _ _ hCharge).1
            have hOutputCost := evalProjections_steps hOutput
            have hRestCost := ih hRest
            cases h
            simp only [List.length_cons, Nat.succ_mul]
            omega

theorem execRelation_static_bound {limit : Nat} {used : Nat} {relation : Relation}
    {result : List Row × Nat} (h : execRelation limit relation used = .ok result) :
    result.2 ≤ used + relationStepBound relation ∧
    result.1.length ≤ sourceRows relation := by
  induction relation generalizing used result with
  | virtualTable schema rows =>
      have hSteps := execVirtual_steps h
      exact ⟨Nat.le_of_eq (by simpa [relationStepBound] using hSteps.1),
        by simp [sourceRows, hSteps.2]⟩
  | filter condition input ih =>
      simp only [execRelation, bind, Except.bind] at h
      split at h
      · contradiction
      next inputResult hInput =>
        have hChild := ih hInput
        have hFilter := execFilter_steps h
        have hMul := Nat.mul_le_mul_right (1 + exprSteps condition) hChild.2
        simp only [relationStepBound, sourceRows]
        omega
  | project emit input ih =>
      simp only [execRelation, bind, Except.bind] at h
      split at h
      · contradiction
      next inputResult hInput =>
        have hChild := ih hInput
        have hProject := execProject_steps h
        have hMul := Nat.mul_le_mul_right (1 + projectionSteps emit) hChild.2
        simp only [relationStepBound, sourceRows]
        omega

theorem RowMatches_length {schema : Schema} {row : Row}
    (h : RowMatches schema row) : row.length = schema.length := by
  induction h with
  | nil => rfl
  | cons hCell hRest ih => simp [ih]

theorem rows_cells (rows : List Row) (schema : Schema)
    (h : ∀ row ∈ rows, RowMatches schema row) :
    (rows.map List.length).sum = rows.length * schema.length := by
  induction rows with
  | nil => simp
  | cons row rest ih =>
      have hRow := RowMatches_length (h row (by simp))
      have hRest : ∀ r ∈ rest, RowMatches schema r := by
        intro r hr
        exact h r (by simp [hr])
      simp [hRow, ih hRest, Nat.succ_mul, Nat.add_comm]

theorem successful_run (p : Program) (h : Successful (execProgram p)) :
    ∃ rows steps,
      execRelation p.maxSteps p.relation 0 = .ok (rows, steps) ∧
      (rows.map List.length).sum ≤ p.maxCells ∧
      rows.all (rowMatches (outputSchema p)) = true ∧
      execProgram p =
        { status := .ok (), schema := outputSchema p, rows := rows,
          steps := steps, cells := (rows.map List.length).sum } := by
  unfold execProgram at h ⊢
  by_cases hValid : validateProgram p = true
  · rw [if_pos hValid] at h ⊢
    cases hRun : execRelation p.maxSteps p.relation 0 with
    | error error => rw [hRun] at h; simp [Successful] at h
    | ok result =>
      rcases result with ⟨rows, steps⟩
      rw [hRun] at h
      simp only at h ⊢
      by_cases hCells : (rows.map List.length).sum ≤ p.maxCells
      · rw [if_pos hCells] at h ⊢
        by_cases hRows : rows.all (rowMatches (outputSchema p)) = true
        · rw [if_pos hRows] at h ⊢
          exact ⟨rows, steps, rfl, hCells, hRows, rfl⟩
        · rw [if_neg hRows] at h; simp [Successful] at h
      · rw [if_neg hCells] at h; simp [Successful] at h
  · rw [if_neg hValid] at h
    simp [Successful] at h

theorem successful_static_step_bound (p : Program) (h : Successful (execProgram p)) :
    (execProgram p).steps ≤ staticStepBound p := by
  obtain ⟨rows, steps, hRun, hCells, hRows, hExec⟩ := successful_run p h
  rw [hExec]
  simpa [staticStepBound] using (execRelation_static_bound hRun).1

theorem successful_static_cell_bound (p : Program) (h : Successful (execProgram p)) :
    (execProgram p).cells ≤ staticCellBound p := by
  obtain ⟨rows, steps, hRun, hCells, hRows, hExec⟩ := successful_run p h
  rw [hExec]
  have hMatch : ∀ row ∈ rows, RowMatches (outputSchema p) row := by
    intro row hRow
    exact rowMatches_sound _ _ (List.all_eq_true.mp hRows row hRow)
  rw [rows_cells rows (outputSchema p) hMatch]
  simpa [staticCellBound] using
    Nat.mul_le_mul_right (outputSchema p).length (execRelation_static_bound hRun).2

theorem successful_schema (p : Program) (h : Successful (execProgram p)) :
    (execProgram p).schema = outputSchema p := by
  obtain ⟨rows, steps, hRun, hCells, hRows, hExec⟩ := successful_run p h
  rw [hExec]

theorem successful_rows_match (p : Program) (h : Successful (execProgram p)) :
    ∀ row ∈ (execProgram p).rows, RowMatches (outputSchema p) row := by
  obtain ⟨rows, steps, hRun, hCells, hRows, hExec⟩ := successful_run p h
  rw [hExec]
  intro row hRow
  apply rowMatches_sound
  exact List.all_eq_true.mp hRows row hRow

theorem successful_steps_bounded (p : Program) (h : Successful (execProgram p)) :
    (execProgram p).steps ≤ p.maxSteps := by
  obtain ⟨rows, steps, hRun, hCells, hRows, hExec⟩ := successful_run p h
  rw [hExec]
  exact execRelation_bounded (Nat.zero_le _) hRun

theorem successful_cells_bounded (p : Program) (h : Successful (execProgram p)) :
    (execProgram p).cells ≤ p.maxCells := by
  obtain ⟨rows, steps, hRun, hCells, hRows, hExec⟩ := successful_run p h
  rw [hExec]
  exact hCells

theorem verified_program_safe (p : Program) (_hVerified : Verified p)
    (hSuccess : Successful (execProgram p)) :
    (execProgram p).schema = outputSchema p ∧
    (∀ row ∈ (execProgram p).rows, RowMatches (outputSchema p) row) ∧
    (execProgram p).steps ≤ p.maxSteps ∧
    (execProgram p).cells ≤ p.maxCells := by
  exact ⟨successful_schema p hSuccess, successful_rows_match p hSuccess,
    successful_steps_bounded p hSuccess, successful_cells_bounded p hSuccess⟩

end SubstraitL2Core
