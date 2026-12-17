/-
L2Core preflight model. The structural pass checks capabilities, types and
loop limits. The executable pass enumerates reads with slice-relative addresses
and records typed output events under step and builder budgets. Its theorem
concerns this Lean model. Cross-language examples exercise the shared subset.
-/

inductive L2Ty where
  | bool
  | int32
  | int64
  | float32
  | float64
  | uint32
  | uint64
  | bytes
  | rowIndex
deriving Repr, DecidableEq

inductive RejectCode where
  | MissingInputCapability
  | MissingOutputBuilder
  | UnknownVariable
  | OutputTypeMismatch
  | OutputNullabilityMismatch
  | InvalidLoopBounds
  | NonMonotoneCursorLoop
  | ResourceBudgetExceeded
  | ConstraintBudgetExceeded
  | ExplicitFailClosed
deriving Repr, DecidableEq

def RejectCode.asString : RejectCode -> String
  | .MissingInputCapability => "missing-input-capability"
  | .MissingOutputBuilder => "missing-output-builder"
  | .UnknownVariable => "unknown-variable"
  | .OutputTypeMismatch => "output-type-mismatch"
  | .OutputNullabilityMismatch => "output-nullability-mismatch"
  | .InvalidLoopBounds => "invalid-loop-bounds"
  | .NonMonotoneCursorLoop => "non-monotone-cursor-loop"
  | .ResourceBudgetExceeded => "resource-budget-exceeded"
  | .ConstraintBudgetExceeded => "constraint-budget-exceeded"
  | .ExplicitFailClosed => "explicit-fail-closed"

inductive ScalarValue where
  | bool (value : Bool)
  | int32 (value : Int)
  | int64 (value : Int)
  | float32Bits (value : Nat)
  | float64Bits (value : Nat)
  | uint32 (value : Nat)
  | uint64 (value : Nat)
  | bytes (value : List Nat)
deriving Repr, DecidableEq

inductive ScalarExpr where
  | const (value : ScalarValue)
  | var (name : String)
  | add (lhs rhs : ScalarExpr)
  | sub (lhs rhs : ScalarExpr)
  | mul (lhs rhs : ScalarExpr)
  | min (lhs rhs : ScalarExpr)
  | max (lhs rhs : ScalarExpr)
  | eq (lhs rhs : ScalarExpr)
  | lt (lhs rhs : ScalarExpr)
  | le (lhs rhs : ScalarExpr)
deriving Repr, DecidableEq

inductive Capability where
  | inputSlice (id : String) (offset : Nat) (length : Nat)
  | scratch (id : String) (maxBytes : Nat)
  | outputBuilder (id : String) (ty : L2Ty) (nullable : Bool) (maxEvents : Nat)
deriving Repr

inductive ArrowEvent where
  | appendValue (builderId : String) (ty : L2Ty)
  | appendNull (builderId : String) (ty : L2Ty)
  | finish (builderId : String)
deriving Repr

inductive Stmt where
  | readInput (capability : String) (offset : ScalarExpr) (width : ScalarExpr) (bind : String)
  | letScalar (name : String) (expr : ScalarExpr)
  | appendValue (builder : String) (value : ScalarExpr)
  | appendNull (builder : String)
  | forRange (index : String) (start : ScalarExpr) (end_ : ScalarExpr) (body : List Stmt)
  | cursorLoop (cursor : String) (limit : ScalarExpr) (progress : ScalarExpr) (body : List Stmt)
  | failClosed (code : String)
deriving Repr

structure Program where
  artifactVersion : Nat
  capabilities : List Capability
  body : List Stmt
  maxRows : Nat
  maxSteps : Option Nat := none
  maxBuilderEvents : Option Nat := none
deriving Repr

abbrev ScalarEnv := List (String × L2Ty)

/-- Lookup the declared output builder's resolved scalar type and nullability.
    Mirrors the Rust `MissingOutputBuilder` / nullability lookup. -/
def builderInfo? (caps : List Capability) (name : String) : Option (L2Ty × Bool) :=
  caps.findSome? fun c => match c with
    | .outputBuilder id ty nullable _ => if id == name then some (ty, nullable) else none
    | _ => none

/-- Lookup the declared input slice's (offset, length).
    Mirrors the Rust `input_capabilities` lookup / `MissingInputCapability`. -/
def inputSlice? (caps : List Capability) (name : String) : Option (Nat × Nat) :=
  caps.findSome? fun c => match c with
    | .inputSlice id offset length => if id == name then some (offset, length) else none
    | _ => none

def scalarLookup? (env : ScalarEnv) (name : String) : Option L2Ty :=
  env.findSome? fun entry => if entry.fst == name then some entry.snd else none

def scalarInsert (name : String) (ty : L2Ty) (env : ScalarEnv) : ScalarEnv :=
  (name, ty) :: env

def typeOfConst : ScalarValue -> L2Ty
  | .bool _ => .bool
  | .int32 _ => .int32
  | .int64 _ => .int64
  | .float32Bits _ => .float32
  | .float64Bits _ => .float64
  | .uint32 _ => .uint32
  | .uint64 _ => .uint64
  | .bytes _ => .bytes

def firstSome (lhs rhs : Option L2Ty) : Option L2Ty :=
  match lhs with
  | some ty => some ty
  | none => rhs

def typeOfExpr? (env : ScalarEnv) : ScalarExpr -> Option L2Ty
  | .const value => some (typeOfConst value)
  | .var name => scalarLookup? env name
  | .add lhs rhs => firstSome (typeOfExpr? env lhs) (typeOfExpr? env rhs)
  | .sub lhs rhs => firstSome (typeOfExpr? env lhs) (typeOfExpr? env rhs)
  | .mul lhs rhs => firstSome (typeOfExpr? env lhs) (typeOfExpr? env rhs)
  | .min lhs rhs => firstSome (typeOfExpr? env lhs) (typeOfExpr? env rhs)
  | .max lhs rhs => firstSome (typeOfExpr? env lhs) (typeOfExpr? env rhs)
  | .eq lhs rhs =>
      if (typeOfExpr? env lhs).isSome && (typeOfExpr? env rhs).isSome then some .bool else none
  | .lt lhs rhs =>
      if (typeOfExpr? env lhs).isSome && (typeOfExpr? env rhs).isSome then some .bool else none
  | .le lhs rhs =>
      if (typeOfExpr? env lhs).isSome && (typeOfExpr? env rhs).isSome then some .bool else none

def exprVarsKnown (env : ScalarEnv) : ScalarExpr -> Bool
  | .const _ => true
  | .var name => (scalarLookup? env name).isSome
  | .add lhs rhs => exprVarsKnown env lhs && exprVarsKnown env rhs
  | .sub lhs rhs => exprVarsKnown env lhs && exprVarsKnown env rhs
  | .mul lhs rhs => exprVarsKnown env lhs && exprVarsKnown env rhs
  | .min lhs rhs => exprVarsKnown env lhs && exprVarsKnown env rhs
  | .max lhs rhs => exprVarsKnown env lhs && exprVarsKnown env rhs
  | .eq lhs rhs => exprVarsKnown env lhs && exprVarsKnown env rhs
  | .lt lhs rhs => exprVarsKnown env lhs && exprVarsKnown env rhs
  | .le lhs rhs => exprVarsKnown env lhs && exprVarsKnown env rhs

def exprWellTyped (env : ScalarEnv) (expr : ScalarExpr) : Bool :=
  exprVarsKnown env expr && (typeOfExpr? env expr).isSome

def constNat? : ScalarExpr -> Option Nat
  | .const (.uint64 value) => some value
  | .const (.uint32 value) => some value
  | .const (.int32 value) => if value < 0 then none else some (Int.toNat value)
  | .const (.int64 value) => if value < 0 then none else some (Int.toNat value)
  | _ => none

def scalarTypeForReadWidth (width : ScalarExpr) : L2Ty :=
  match constNat? width with
  | some 4 => .int32
  | some 8 => .int64
  | _ => .bytes

def isMonotoneProgress (cursor : String) : ScalarExpr -> Bool
  | .add (.var name) rhs =>
      name == cursor &&
        match constNat? rhs with
        | some value => decide (value > 0)
        | none => false
  | _ => false

-- Only prune invalid literals here. Dynamic expressions are obligations
-- for recordRead, which must resolve them before constructing a trace.
def staticReadPossible (_sliceOffset sliceLen : Nat) (offset width : ScalarExpr) : Bool :=
  match constNat? offset, constNat? width with
  | some off, some len =>
      decide (off + len ≤ sliceLen ∧ sliceLen < 2^64)
  | _, _ => true

/- builder_events_typed checker: output type match + nullability + declared builder
   + expression-derived value typing. Reject vocabulary mirrored:
   MissingOutputBuilder, UnknownVariable, OutputTypeMismatch,
   OutputNullabilityMismatch. -/
mutual
  def checkTypedStmt (caps : List Capability) (env : ScalarEnv) : Stmt -> Option ScalarEnv
    | .appendValue builder value =>
        match builderInfo? caps builder, typeOfExpr? env value with
        | some (expected, _), some actual =>
            if exprVarsKnown env value && expected == actual then some env else none
        | _, _ => none
    | .appendNull builder =>
        match builderInfo? caps builder with
        | some (_, nullable) => if nullable then some env else none
        | none => none
    | .letScalar name expr =>
        match typeOfExpr? env expr with
        | some ty => if exprVarsKnown env expr then some (scalarInsert name ty env) else none
        | none => none
    | .readInput _ _ width bind =>
        if exprWellTyped env width then some (scalarInsert bind (scalarTypeForReadWidth width) env) else none
    | .forRange index _ _ body =>
        checkTypedBody caps (scalarInsert index .rowIndex env) body |>.map fun _ => env
    | .cursorLoop cursor _ _ body =>
        checkTypedBody caps (scalarInsert cursor .rowIndex env) body |>.map fun _ => env
    | .failClosed _ => none

  def checkTypedBody (caps : List Capability) (env : ScalarEnv) : List Stmt -> Option ScalarEnv
    | [] => some env
    | s :: rest =>
        match checkTypedStmt caps env s with
        | some next => checkTypedBody caps next rest
        | none => none
end

def checkTyped (caps : List Capability) (body : List Stmt) : Bool :=
  (checkTypedBody caps [] body).isSome

/- no_ambient_authority checker: declared input capability + known ReadInput
   expressions + concrete read spatial bounds where constants are available +
   declared output builder. Reject vocabulary mirrored: MissingInputCapability,
   MissingOutputBuilder, UnknownVariable. -/
mutual
  def checkAuthorityStmt (caps : List Capability) (env : ScalarEnv) : Stmt -> Option ScalarEnv
    | .readInput cap offset width bind =>
        match inputSlice? caps cap with
        | some (sliceOffset, sliceLen) =>
            if exprWellTyped env offset && exprWellTyped env width &&
              staticReadPossible sliceOffset sliceLen offset width then
              some (scalarInsert bind (scalarTypeForReadWidth width) env)
            else none
        | none => none
    | .appendValue builder value =>
        match builderInfo? caps builder with
        | some _ => if exprWellTyped env value then some env else none
        | none => none
    | .appendNull builder =>
        match builderInfo? caps builder with
        | some _ => some env
        | none => none
    | .letScalar name expr =>
        match typeOfExpr? env expr with
        | some ty => if exprVarsKnown env expr then some (scalarInsert name ty env) else none
        | none => none
    | .forRange index _ _ body =>
        checkAuthorityBody caps (scalarInsert index .rowIndex env) body |>.map fun _ => env
    | .cursorLoop cursor _ _ body =>
        checkAuthorityBody caps (scalarInsert cursor .rowIndex env) body |>.map fun _ => env
    | .failClosed _ => none

  def checkAuthorityBody (caps : List Capability) (env : ScalarEnv) : List Stmt -> Option ScalarEnv
    | [] => some env
    | s :: rest =>
        match checkAuthorityStmt caps env s with
        | some next => checkAuthorityBody caps next rest
        | none => none
end

def checkAuthority (caps : List Capability) (body : List Stmt) : Bool :=
  (checkAuthorityBody caps [] body).isSome

theorem checked_readInput_declared
    (caps : List Capability) (env : ScalarEnv) (cap : String)
    (offset width : ScalarExpr) (bind : String) (next : ScalarEnv) :
    checkAuthorityStmt caps env (.readInput cap offset width bind) = some next ->
      ∃ sliceOffset sliceLen,
        inputSlice? caps cap = some (sliceOffset, sliceLen) ∧
        exprWellTyped env offset = true ∧
        exprWellTyped env width = true ∧
        staticReadPossible sliceOffset sliceLen offset width = true := by
  intro h
  cases hSlice : inputSlice? caps cap with
  | none =>
      simp [checkAuthorityStmt, hSlice] at h
  | some slice =>
      cases slice with
      | mk sliceOffset sliceLen =>
          by_cases hOffset : exprWellTyped env offset
          · by_cases hWidth : exprWellTyped env width
            · by_cases hRange : staticReadPossible sliceOffset sliceLen offset width
              · refine ⟨sliceOffset, sliceLen, rfl, hOffset, hWidth, hRange⟩
              · simp [checkAuthorityStmt, hSlice, hOffset, hWidth, hRange] at h
            · simp [checkAuthorityStmt, hSlice, hOffset, hWidth] at h
          · simp [checkAuthorityStmt, hSlice, hOffset] at h

/- finite_bounds checker: ForRange finite constant bounds + row budget;
   CursorLoop monotone progress + finite constant row budget. Reject vocabulary
   mirrored: InvalidLoopBounds, NonMonotoneCursorLoop, ResourceBudgetExceeded,
   UnknownVariable. -/
mutual
  def checkBoundsStmt (caps : List Capability) (maxRows : Nat) (env : ScalarEnv) : Stmt -> Option ScalarEnv
    | .forRange index start end_ body =>
        match constNat? start, constNat? end_ with
        | some s, some e =>
            if exprVarsKnown env start && exprVarsKnown env end_ && decide (e >= s) && decide (e - s <= maxRows) then
              checkBoundsBody caps maxRows (scalarInsert index .rowIndex env) body |>.map fun _ => env
            else none
        | _, _ => none
    | .cursorLoop cursor limit progress body =>
        match constNat? limit with
        | some n =>
            if isMonotoneProgress cursor progress && decide (n <= maxRows) then
              checkBoundsBody caps maxRows (scalarInsert cursor .rowIndex env) body |>.map fun _ => env
            else none
        | none => none
    | .readInput _ offset width bind =>
        if exprWellTyped env offset && exprWellTyped env width then
          some (scalarInsert bind (scalarTypeForReadWidth width) env)
        else none
    | .letScalar name expr =>
        match typeOfExpr? env expr with
        | some ty => if exprVarsKnown env expr then some (scalarInsert name ty env) else none
        | none => none
    | .appendValue _ value =>
        if exprWellTyped env value then some env else none
    | .appendNull _ => some env
    | .failClosed _ => none

  def checkBoundsBody (caps : List Capability) (maxRows : Nat) (env : ScalarEnv) : List Stmt -> Option ScalarEnv
    | [] => some env
    | s :: rest =>
        match checkBoundsStmt caps maxRows env s with
        | some next => checkBoundsBody caps maxRows next rest
        | none => none
end

def checkBounds (caps : List Capability) (maxRows : Nat) (body : List Stmt) : Bool :=
  (checkBoundsBody caps maxRows [] body).isSome

def finite_bounds (p : Program) : Prop :=
  checkBounds p.capabilities p.maxRows p.body = true

def builder_events_typed (p : Program) : Prop :=
  checkTyped p.capabilities p.body = true

def no_ambient_authority (p : Program) : Prop :=
  checkAuthority p.capabilities p.body = true

def StaticVerified (p : Program) : Prop :=
  finite_bounds p /\ builder_events_typed p /\ no_ambient_authority p

def Safe (p : Program) : Prop :=
  builder_events_typed p /\ no_ambient_authority p

theorem builder_events_well_formed (p : Program) :
    StaticVerified p -> builder_events_typed p := by
  intro h
  exact h.right.left

theorem structural_safe_projection (p : Program) :
    StaticVerified p -> Safe p := by
  intro h
  exact And.intro h.right.left h.right.right

def u64 (value : Nat) : ScalarExpr :=
  .const (.uint64 value)

def firstRejectOfExpr? (env : ScalarEnv) : ScalarExpr -> Option RejectCode
  | .const _ => none
  | .var name => if (scalarLookup? env name).isSome then none else some .UnknownVariable
  | .add lhs rhs => firstRejectOfExpr? env lhs <|> firstRejectOfExpr? env rhs
  | .sub lhs rhs => firstRejectOfExpr? env lhs <|> firstRejectOfExpr? env rhs
  | .mul lhs rhs => firstRejectOfExpr? env lhs <|> firstRejectOfExpr? env rhs
  | .min lhs rhs => firstRejectOfExpr? env lhs <|> firstRejectOfExpr? env rhs
  | .max lhs rhs => firstRejectOfExpr? env lhs <|> firstRejectOfExpr? env rhs
  | .eq lhs rhs => firstRejectOfExpr? env lhs <|> firstRejectOfExpr? env rhs
  | .lt lhs rhs => firstRejectOfExpr? env lhs <|> firstRejectOfExpr? env rhs
  | .le lhs rhs => firstRejectOfExpr? env lhs <|> firstRejectOfExpr? env rhs

mutual
  def classifyStmt? (caps : List Capability) (maxRows : Nat) (env : ScalarEnv) : Stmt -> Option RejectCode × ScalarEnv
    | .forRange index start end_ body =>
        match constNat? end_, constNat? start with
        | some e, some s =>
            if decide (e >= s) then
              if decide (e - s <= maxRows) then
                match classifyBody? caps maxRows (scalarInsert index .rowIndex env) body with
                | (none, _) => (none, env)
                | (some code, _) => (some code, env)
              else (some .ResourceBudgetExceeded, env)
            else (some .InvalidLoopBounds, env)
        | _, _ => (some .InvalidLoopBounds, env)
    | .cursorLoop cursor limit progress body =>
        if !isMonotoneProgress cursor progress then
          (some .NonMonotoneCursorLoop, env)
        else
          match constNat? limit with
          | some n =>
              if decide (n <= maxRows) then
                match classifyBody? caps maxRows (scalarInsert cursor .rowIndex env) body with
                | (none, _) => (none, env)
                | (some code, _) => (some code, env)
              else (some .ResourceBudgetExceeded, env)
          | none => (some .InvalidLoopBounds, env)
    | .readInput cap offset width bind =>
        match inputSlice? caps cap with
        | some (sliceOffset, sliceLen) =>
            if exprWellTyped env offset && exprWellTyped env width then
              if staticReadPossible sliceOffset sliceLen offset width then
                (none, scalarInsert bind (scalarTypeForReadWidth width) env)
              else (some .MissingInputCapability, env)
            else (some .UnknownVariable, env)
        | none => (some .MissingInputCapability, env)
    | .letScalar name expr =>
        match typeOfExpr? env expr with
        | some ty =>
            if exprVarsKnown env expr then
              (none, scalarInsert name ty env)
            else (some .UnknownVariable, env)
        | none => (some .UnknownVariable, env)
    | .appendValue builder value =>
        match builderInfo? caps builder, typeOfExpr? env value with
        | some (expected, _), some actual =>
            if exprVarsKnown env value && expected == actual then
              (none, env)
            else (some .OutputTypeMismatch, env)
        | none, _ => (some .MissingOutputBuilder, env)
        | _, none => (some .UnknownVariable, env)
    | .appendNull builder =>
        match builderInfo? caps builder with
        | none => (some .MissingOutputBuilder, env)
        | some (_, nullable) =>
            if nullable then (none, env) else (some .OutputNullabilityMismatch, env)
    | .failClosed _ => (some .ExplicitFailClosed, env)

  def classifyBody? (caps : List Capability) (maxRows : Nat) (env : ScalarEnv) : List Stmt -> Option RejectCode × ScalarEnv
    | [] => (none, env)
    | s :: rest =>
        match classifyStmt? caps maxRows env s with
        | (some code, next) => (some code, next)
        | (none, next) => classifyBody? caps maxRows next rest
end

inductive ModeledEvent where
  | appendValue (builderId : String) (ty : L2Ty)
  | appendNull (builderId : String) (ty : L2Ty)
deriving Repr

inductive ExecutionStatus where
  | running
  | finished
  | failClosed
deriving Repr, DecidableEq

def eventWellTyped (caps : List Capability) : ModeledEvent -> Bool
  | .appendValue builder ty =>
      match builderInfo? caps builder with
      | some (expected, _) => expected == ty
      | none => false
  | .appendNull builder ty =>
      match builderInfo? caps builder with
      | some (expected, nullable) => nullable && expected == ty
      | none => false


/- The executable checker tracks byte addresses, not the contents of a file.
   A loaded scalar can be emitted but is opaque as an address. Unknown
   addresses fail before creating a read. Induction variables and let-bound
   address expressions use checked unsigned arithmetic at every node. -/
abbrev Values := List (String × Option Nat)

def checkedNat (n : Nat) : Option Nat :=
  if n < 2^64 then some n else none

def evalAddress (env : Values) : ScalarExpr → Option Nat
  | .var id => (env.lookup id).join
  | .const v => (constNat? (.const v)).bind checkedNat
  | .add a b => do checkedNat ((← evalAddress env a) + (← evalAddress env b))
  | .mul a b => do checkedNat ((← evalAddress env a) * (← evalAddress env b))
  | .sub a b => do
      let l ← evalAddress env a
      let r ← evalAddress env b
      guard (r ≤ l)
      return l - r
  | .min a b => do return min (← evalAddress env a) (← evalAddress env b)
  | .max a b => do return max (← evalAddress env a) (← evalAddress env b)
  | _ => none

structure ModeledRead where
  capability : String
  offset : Nat
  width : Nat
deriving Repr

def InSlice (p : Program) (r : ModeledRead) : Prop :=
  ∃ base len, inputSlice? p.capabilities r.capability = some (base, len) ∧
    r.offset + r.width ≤ len ∧ len < 2^64

def Program.steps (p : Program) := p.maxSteps.getD (8 * p.maxRows + 16)
def Program.eventLimit (p : Program) := p.maxBuilderEvents.getD p.maxRows

def builderLimit (caps : List Capability) (builder : String) : Nat :=
  (caps.findSome? fun c => match c with
    | .outputBuilder id _ _ limit => if id == builder then some limit else none
    | _ => none).getD 0

def ModeledEvent.builder : ModeledEvent → String
  | .appendValue id _ | .appendNull id _ => id

/-- Reads and events are accumulated in reverse order. Each insertion must
    preserve the invariants, including the per-builder emission budget. -/
structure Machine (p : Program) where
  types : ScalarEnv := []
  values : Values := []
  reads : List ModeledRead := []
  events : List ModeledEvent := []
  steps : Nat := 0
  visits : Nat := 0
  safeReads : ∀ r ∈ reads, InSlice p r
  typed : events.all (eventWellTyped p.capabilities) = true
  bounded : events.length ≤ p.eventLimit
  perBuilder : ∀ b, events.countP (fun e => e.builder == b) ≤ builderLimit p.capabilities b
  stepBound : steps ≤ p.steps

def initialMachine (p : Program) : Machine p :=
  { safeReads := by simp, typed := by simp, bounded := by simp,
    perBuilder := by simp, stepBound := by simp }

abbrev Action (p : Program) := Machine p → Except RejectCode (Machine p)

def chargeStep {p : Program} (s : Machine p) : Except RejectCode (Machine p) :=
  if h : s.steps + 1 ≤ p.steps then
    .ok { s with steps := s.steps + 1, stepBound := h }
  else .error .ResourceBudgetExceeded

def emit {p : Program} (s : Machine p) (e : ModeledEvent) : Except RejectCode (Machine p) := do
  if ht : eventWellTyped p.capabilities e = true then
    if hn : s.events.length + 1 ≤ p.eventLimit then
      if hb : s.events.countP (fun x => x.builder == e.builder) + 1 ≤
          builderLimit p.capabilities e.builder then
        return { s with
          events := e :: s.events
          typed := by simp [ht, s.typed]
          bounded := hn
          perBuilder := by
            intro b
            by_cases he : e.builder = b
            · subst b
              simpa [List.countP_cons] using hb
            · simpa [List.countP_cons, he] using s.perBuilder b }
      else throw .ResourceBudgetExceeded
    else throw .ResourceBudgetExceeded
  else throw .OutputTypeMismatch

def recordRead {p : Program} (s : Machine p) (cap : String)
    (offset width : ScalarExpr) (bind : String) : Except RejectCode (Machine p) := do
  let some off := evalAddress s.values offset | throw .MissingInputCapability
  let some w := evalAddress s.values width | throw .MissingInputCapability
  match h : inputSlice? p.capabilities cap with
  | none => throw .MissingInputCapability
  | some (base, len) =>
    if fits : off + w ≤ len ∧ len < 2^64 then
      return { s with
        types := scalarInsert bind (scalarTypeForReadWidth width) s.types
        values := (bind, none) :: s.values
        reads := ⟨cap, off, w⟩ :: s.reads
        safeReads := by
          intro r hr
          rcases List.mem_cons.mp hr with eq | earlier
          · subst r
            exact ⟨base, len, h, fits⟩
          · exact s.safeReads r earlier }
    else throw .MissingInputCapability

/-- Each nonempty iteration runs the entire body. The outer environment
    is restored between iterations. The trace and budgets are cumulative. -/
def runLoop {p : Program} (name : String) (step : Nat) (body : Action p)
    : Nat → Nat → Action p
  | 0, _, s => .ok s
  | count+1, i, s => do
    let after ← body { s with
      types := scalarInsert name .rowIndex s.types
      values := (name, some i) :: s.values
      visits := s.visits + 1 }
    runLoop name step body count (i + step)
      { after with types := s.types, values := s.values }

/-- Fixed-cost loop bodies multiply their observable effects by the number
    of iterations. The nested visit count excludes the outer induction step. -/
theorem loop_effects {p : Program} (name : String) (step : Nat) (body : Action p)
    (nested emitted : Nat)
    (cost : ∀ s t, body s = .ok t →
      t.visits = s.visits + nested ∧ t.events.length = s.events.length + emitted)
    (count start : Nat) (s t : Machine p)
    (ok : runLoop name step body count start s = .ok t) :
    t.visits = s.visits + count * (1 + nested) ∧
    t.events.length = s.events.length + count * emitted := by
  induction count generalizing start s with
  | zero =>
    simp [runLoop] at ok
    subst t; simp
  | succ count ih =>
    simp only [runLoop, bind, Except.bind] at ok
    split at ok
    · contradiction
    next mid stepOK =>
      have effect := cost _ mid stepOK
      have rest := ih _ _ ok
      simp only [Nat.succ_mul] at *
      omega

mutual
  def execStmt (p : Program) : Stmt → Action p
    | .readInput cap off width bind, s => recordRead s cap off width bind
    | .letScalar name expr, s => do
      let some ty := typeOfExpr? s.types expr | throw .UnknownVariable
      return { s with
        types := scalarInsert name ty s.types
        values := (name, evalAddress s.values expr) :: s.values }
    | .appendValue b expr, s => do
      let some ty := typeOfExpr? s.types expr | throw .UnknownVariable
      emit s (.appendValue b ty)
    | .appendNull b, s => do
      let some (ty, _) := builderInfo? p.capabilities b | throw .MissingOutputBuilder
      emit s (.appendNull b ty)
    | .forRange name start stop body, s => do
      let some lo := constNat? start | throw .InvalidLoopBounds
      let some hi := constNat? stop | throw .InvalidLoopBounds
      if lo > hi || hi ≥ 2^64 then throw .InvalidLoopBounds
      if hi - lo > p.maxRows then throw .ResourceBudgetExceeded
      if body.isEmpty then return s
      runLoop name 1 (execBody p body) (hi - lo) lo s
    | .cursorLoop name limit progress body, s => do
      let some n := constNat? limit | throw .InvalidLoopBounds
      let .add (.var id) delta := progress | throw .NonMonotoneCursorLoop
      let some step := constNat? delta | throw .NonMonotoneCursorLoop
      if id != name || step == 0 || step ≥ 2^64 then throw .NonMonotoneCursorLoop
      if n > p.maxRows || n ≥ 2^64 then throw .ResourceBudgetExceeded
      if body.isEmpty then return s
      runLoop name step (execBody p body) ((n + step - 1) / step) 0 s
    | .failClosed _, _ => .error .ExplicitFailClosed

  def execBody (p : Program) : List Stmt → Action p
    | [], s => .ok s
    | stmt :: rest, s => do
      let next ← execStmt p stmt (← chargeStep s)
      execBody p rest next
end

/-- Structural checks also cover dead bodies. The second pass resolves each
    dynamic range and charges the actual visits before acceptance. -/
def checkRun (p : Program) : Except RejectCode (Machine p) :=
  match (classifyBody? p.capabilities p.maxRows [] p.body).fst with
  | some reason => .error reason
  | none => execBody p p.body (initialMachine p)

def classifyProgram? (p : Program) : Option RejectCode :=
  match checkRun p with
  | .ok _ => none
  | .error code => some code

def Verified (p : Program) : Prop :=
  StaticVerified p ∧ classifyProgram? p = none

structure Execution where
  status : ExecutionStatus
  reads : List ModeledRead := []
  events : List ModeledEvent := []
  steps : Nat := 0
  visits : Nat := 0

def execProgram (p : Program) : Execution :=
  match checkRun p with
  | .error _ => {status := .failClosed}
  | .ok s => { status := .finished, reads := s.reads.reverse, events := s.events.reverse,
               steps := s.steps, visits := s.visits }

def ModeledExecutionSafe (p : Program) : Prop :=
  let out := execProgram p
  out.status = .finished ∧
  (∀ r ∈ out.reads, InSlice p r) ∧
  out.events.all (eventWellTyped p.capabilities) = true ∧
  out.events.length ≤ p.eventLimit ∧ out.steps ≤ p.steps ∧
  (∀ b, out.events.countP (fun e => e.builder == b) ≤ builderLimit p.capabilities b) ∧
  finite_bounds p ∧ no_ambient_authority p ∧ builder_events_typed p

/-- The preflight model proves properties of the actual enumerated reads and
    append events. It makes no statement about native pointers or Arrow bytes. -/
theorem accepted_program_safe (p : Program) :
    Verified p → ModeledExecutionSafe p := by
  rintro ⟨⟨hf, ht, ha⟩, h⟩
  unfold classifyProgram? at h
  unfold ModeledExecutionSafe execProgram
  cases run : checkRun p with
  | error code => simp [run] at h
  | ok s =>
    refine ⟨rfl, ?_, ?_, ?_, s.stepBound, ?_, hf, ha, ht⟩
    · simpa using s.safeReads
    · simpa [List.all_reverse] using s.typed
    · simpa using s.bounded
    · simpa using s.perBuilder


/-- Project the decoded Kernel's builders into Substrait base_schema order.
    Each field carries its name, modeled scalar type and nullable flag.
    Wire parsing and conversion from Substrait types are outside this model. -/
abbrev KernelField := String × L2Ty × Bool

def kernelSchema : List Capability → List KernelField
  | [] => []
  | .outputBuilder name ty nullable _ :: rest =>
      (name, ty, nullable) :: kernelSchema rest
  | _ :: rest => kernelSchema rest

def schemaField? (fields : List KernelField) (name : String) : Option (L2Ty × Bool) :=
  fields.findSome? fun f => if f.1 == name then some f.2 else none

theorem kernel_schema_lookup (caps : List Capability) (name : String) :
    schemaField? (kernelSchema caps) name = builderInfo? caps name := by
  induction caps with
  | nil => rfl
  | cons c rest ih =>
    unfold schemaField? builderInfo? at ih
    cases c <;> simp only [schemaField?, kernelSchema, builderInfo?, List.findSome?, ih]

def matchesSchema (fields : List KernelField) : ModeledEvent → Bool
  | .appendValue name ty =>
    match schemaField? fields name with
    | some (expected, _) => expected == ty
    | none => false
  | .appendNull name ty =>
    match schemaField? fields name with
    | some (expected, nullable) => nullable && expected == ty
    | none => false

/-- When the decoded base_schema agrees with the program, each emitted
    value has the advertised type and nulls require a nullable field. -/
theorem accepted_kernel_output_safe (p : Program) (fields : List KernelField)
    (verified : Verified p) (agrees : fields = kernelSchema p.capabilities) :
    (execProgram p).events.all (matchesSchema fields) = true := by
  subst fields
  have same : matchesSchema (kernelSchema p.capabilities) = eventWellTyped p.capabilities := by
    funext e
    cases e <;> simp [matchesSchema, eventWellTyped, kernel_schema_lookup]
  rw [same]
  exact (accepted_program_safe p verified).2.2.1

theorem verified_program_finishes (p : Program) (h : Verified p) :
    (execProgram p).status = .finished :=
  (accepted_program_safe p h).1

theorem verified_program_reads_in_bounds (p : Program) (h : Verified p)
    (r : ModeledRead) (hr : r ∈ (execProgram p).reads) :
    ∃ base len, inputSlice? p.capabilities r.capability = some (base, len) ∧
      base ≤ base + r.offset ∧ base + r.offset + r.width ≤ base + len := by
  obtain ⟨base, len, lookup, bound, _⟩ := (accepted_program_safe p h).2.1 r hr
  exact ⟨base, len, lookup, by omega, by omega⟩

def classificationString (code : Option RejectCode) : String :=
  match code with
  | some reject => reject.asString
  | none => "accepted"

def correspondenceLine (id : String) (program : Program) : String :=
  "correspondence:" ++ id ++ ":" ++ classificationString (classifyProgram? program)

def validLetScalarAppendProgram : Program :=
  {
    artifactVersion := 1,
    capabilities := [
      .outputBuilder "out" .int32 false 8
    ],
    body := [
      .letScalar "x" (.const (.int32 7)),
      .appendValue "out" (.var "x")
    ],
    maxRows := 8
  }

def unknownVariableProgram : Program :=
  {
    artifactVersion := 1,
    capabilities := [
      .outputBuilder "out" .int32 false 8
    ],
    body := [
      .appendValue "out" (.var "missing")
    ],
    maxRows := 8
  }

def validCursorProgram : Program :=
  {
    artifactVersion := 1,
    capabilities := [
      .outputBuilder "out" .rowIndex false 8
    ],
    body := [
      .cursorLoop "cursor" (u64 3) (.add (.var "cursor") (u64 1)) [
        .appendValue "out" (.var "cursor")
      ]
    ],
    maxRows := 8
  }

def sampleCopyProgram : Program :=
  {
    artifactVersion := 1,
    capabilities := [
      .inputSlice "input0" 0 16,
      .outputBuilder "out0" .int32 true 4
    ],
    body := [
      .forRange "i" (u64 0) (u64 4) [
        .readInput "input0" (.add (.var "i") (u64 0)) (u64 4) "value",
        .appendValue "out0" (.var "value")
      ]
    ],
    maxRows := 4
  }

def missingInputProgram : Program :=
  { sampleCopyProgram with capabilities := [ .outputBuilder "out0" .int32 true 4 ] }

def missingOutputProgram : Program :=
  { sampleCopyProgram with body := [ .appendNull "missing" ] }

def invalidLoopBoundsProgram : Program :=
  { sampleCopyProgram with body := [ .forRange "i" (u64 4) (u64 0) [] ] }

def nonMonotoneCursorProgram : Program :=
  { sampleCopyProgram with body := [ .cursorLoop "cursor" (u64 4) (.var "cursor") [] ] }

def resourceBudgetProgram : Program :=
  { sampleCopyProgram with body := [ .forRange "i" (u64 0) (u64 5) [] ] }

def outputTypeMismatchProgram : Program :=
  { sampleCopyProgram with body := [ .appendValue "out0" (.const (.bool true)) ] }

def outputNullabilityMismatchProgram : Program :=
  {
    sampleCopyProgram with
    capabilities := [
      .inputSlice "input0" 0 16,
      .outputBuilder "out0" .int32 false 4
    ],
    body := [ .appendNull "out0" ]
  }

def fuzz000LetAddProgram : Program :=
  {
    sampleCopyProgram with
    body := [
      .letScalar "x" (.const (.int32 7)),
      .letScalar "y" (.add (.var "x") (.const (.int32 1))),
      .appendValue "out0" (.var "y")
    ]
  }

def fuzz001EqBoolProgram : Program :=
  {
    sampleCopyProgram with
    capabilities := [
      .inputSlice "input0" 0 16,
      .outputBuilder "out0" .bool false 4
    ],
    body := [
      .appendValue "out0" (.eq (.const (.int32 1)) (.const (.int32 1)))
    ]
  }

def fuzz002ReadBytesMismatchProgram : Program :=
  {
    sampleCopyProgram with
    body := [
      .readInput "input0" (u64 0) (u64 3) "value",
      .appendValue "out0" (.var "value")
    ]
  }

def readOutOfBoundsProgram : Program :=
  {
    sampleCopyProgram with
    body := [
      .readInput "input0" (u64 16) (u64 4) "value"
    ]
  }

def fuzz003Float32Program : Program :=
  {
    sampleCopyProgram with
    capabilities := [
      .outputBuilder "score32" .float32 false 4
    ],
    body := [
      .appendValue "score32" (.const (.float32Bits 1069547520))
    ]
  }

def fuzz004Float64NullableProgram : Program :=
  {
    sampleCopyProgram with
    capabilities := [
      .outputBuilder "score64" .float64 true 4
    ],
    body := [
      .appendValue "score64" (.const (.float64Bits 13835621005235585024)),
      .appendNull "score64"
    ]
  }

def failClosedProgram : Program :=
  { sampleCopyProgram with body := [ .failClosed "test-fail-closed" ] }

def correspondenceReportLines : List String := [
  correspondenceLine "matrix-accepted-copy" sampleCopyProgram,
  correspondenceLine "matrix-missing-input-capability" missingInputProgram,
  correspondenceLine "matrix-missing-output-builder" missingOutputProgram,
  correspondenceLine "matrix-invalid-loop-bounds" invalidLoopBoundsProgram,
  correspondenceLine "matrix-non-monotone-cursor-loop" nonMonotoneCursorProgram,
  correspondenceLine "matrix-resource-budget-exceeded" resourceBudgetProgram,
  correspondenceLine "matrix-unknown-variable" unknownVariableProgram,
  correspondenceLine "matrix-output-type-mismatch" outputTypeMismatchProgram,
  correspondenceLine "matrix-output-nullability-mismatch" outputNullabilityMismatchProgram,
  correspondenceLine "fuzz-000-let-add-int32" fuzz000LetAddProgram,
  correspondenceLine "fuzz-001-eq-bool" fuzz001EqBoolProgram,
  correspondenceLine "fuzz-002-read-width-bytes-mismatch" fuzz002ReadBytesMismatchProgram,
  correspondenceLine "matrix-read-out-of-bounds" readOutOfBoundsProgram,
  correspondenceLine "fuzz-003-float32-builder" fuzz003Float32Program,
  correspondenceLine "fuzz-004-float64-nullable-builder" fuzz004Float64NullableProgram,
  correspondenceLine "matrix-explicit-fail-closed" failClosedProgram
]

def correspondenceReport : String :=
  String.intercalate "\n" correspondenceReportLines

example : checkTyped validLetScalarAppendProgram.capabilities validLetScalarAppendProgram.body = true := by
  native_decide

example : checkTyped unknownVariableProgram.capabilities unknownVariableProgram.body = false := by
  native_decide

example : checkBounds validCursorProgram.capabilities validCursorProgram.maxRows validCursorProgram.body = true := by
  native_decide

example : classifyProgram? sampleCopyProgram = none := by
  native_decide

example : classifyProgram? failClosedProgram = some .ExplicitFailClosed := by
  native_decide

example : classifyProgram? readOutOfBoundsProgram = some .MissingInputCapability := by
  native_decide

example : classifyProgram? missingInputProgram = some .MissingInputCapability := by
  native_decide

example : classifyProgram? nonMonotoneCursorProgram = some .NonMonotoneCursorLoop := by
  native_decide

example : (execProgram sampleCopyProgram).status = .finished := by
  native_decide

example : (execProgram sampleCopyProgram).reads.map (·.offset) = [0, 1, 2, 3] := by
  native_decide

def outOfBoundsReadProgram : Program :=
  {
    sampleCopyProgram with
    body := [
      .readInput "input0" (u64 32) (u64 4) "value"
    ]
  }

example : (execProgram outOfBoundsReadProgram).status = .failClosed := by
  native_decide

example : (execProgram outOfBoundsReadProgram).events.isEmpty = true := by
  native_decide

example : (execProgram sampleCopyProgram).events.all (eventWellTyped sampleCopyProgram.capabilities) = true := by
  native_decide

example : (execProgram sampleCopyProgram).events.length = 4 := by
  native_decide

example : (execProgram failClosedProgram).status = .failClosed := by
  native_decide

/- Phase 2: checkAppendTrace and direct-predicate soundness.

   Narrow-M3 checker for pure append-event traces.  The soundness theorem is
   direct-predicate style: checkAppendTrace true implies the trace satisfies
   eventWellTyped (builder-type match + nullable match) and length <= maxRows.

   The execAppend family is an independent chronological executor for
   pure-append programs. KRefinement.lean proves its accepted-run trace
   equivalence with the modeled executor and transfers the safety invariants.
-/

-- ---------------------------------------------------------------------------
-- Independent executor for pure append programs (executable evidence)
-- ---------------------------------------------------------------------------

def execAppendStmt (caps : List Capability) (stmt : Stmt) (events : List ModeledEvent)
    : List ModeledEvent :=
  match stmt with
  | .appendValue builder _ =>
      match builderInfo? caps builder with
      | some (expected, _) => events ++ [.appendValue builder expected]
      | none => events
  | .appendNull builder =>
      match builderInfo? caps builder with
      | some (ty, nullable) =>
          if nullable then events ++ [.appendNull builder ty] else events
      | none => events
  | _ => events

def execAppendBody (caps : List Capability) (body : List Stmt) (events : List ModeledEvent)
    : List ModeledEvent :=
  match body with
  | [] => events
  | stmt :: rest => execAppendBody caps rest (execAppendStmt caps stmt events)

def execAppendProgram (p : Program) : List ModeledEvent :=
  execAppendBody p.capabilities p.body []

-- ---------------------------------------------------------------------------
-- checkAppendTrace: lightweight predicate checker
-- ---------------------------------------------------------------------------

def checkAppendEvent (caps : List Capability) : ModeledEvent -> Bool
  | .appendValue builder ty =>
      match builderInfo? caps builder with
      | some (expected, _) => expected == ty
      | none => false
  | .appendNull builder ty =>
      match builderInfo? caps builder with
      | some (expected, nullable) => nullable && expected == ty
      | none => false

def checkAppendTrace (caps : List Capability) (maxRows : Nat) (trace : List ModeledEvent) : Bool :=
  trace.all (checkAppendEvent caps) = true && trace.length <= maxRows

-- Direct-predicate soundness: checkAppendTrace implies eventWellTyped
-- (the two predicates are extensionally equal for append events)
theorem checkAppendTrace_sound_eventsTyped
    (caps : List Capability) (maxRows : Nat) (trace : List ModeledEvent) :
    checkAppendTrace caps maxRows trace = true ->
      trace.all (eventWellTyped caps) = true := by
  intro h
  simp [checkAppendTrace] at h
  have hElem : ∀ e ∈ trace, eventWellTyped caps e = true := by
    intro e he
    have hCheck : checkAppendEvent caps e = true := by
      have hAll := h.1
      exact hAll e he
    have hEq : eventWellTyped caps e = checkAppendEvent caps e := by
      cases e with
      | appendValue builder ty =>
          simp [eventWellTyped, checkAppendEvent]
      | appendNull builder ty =>
          simp [eventWellTyped, checkAppendEvent]
    rw [hEq]
    exact hCheck
  simp [List.all_eq_true]
  exact hElem

theorem checkAppendTrace_sound_length
    (caps : List Capability) (maxRows : Nat) (trace : List ModeledEvent) :
    checkAppendTrace caps maxRows trace = true ->
      trace.length <= maxRows := by
  intro h
  simp [checkAppendTrace] at h
  exact h.right

-- ---------------------------------------------------------------------------
-- Pure-append vocabulary used by the independent reference executor.
-- Accepted-run equivalence and safety transfer are proved in KRefinement.lean.
-- ---------------------------------------------------------------------------

def isPureAppendStmt : Stmt -> Bool
  | .appendValue _ _ => true
  | .appendNull _ => true
  | _ => false

def isPureAppendBody : List Stmt -> Bool
  | [] => true
  | stmt :: rest => isPureAppendStmt stmt && isPureAppendBody rest

-- The core soundness property: for pure-append programs, execAppendProgram
-- produces a trace that passes checkAppendTrace.  This bridges the
-- independent executor back to the proven safety invariants.
--
-- Proof: each AppendValue/AppendNull stmt adds an event whose type matches
-- builderInfo?.  The trace length is bounded by body.length which is <= maxRows.
-- Together, checkAppendTrace evaluates to true.

theorem execAppendStmt_checkEvent
    (caps : List Capability) (stmt : Stmt) (events : List ModeledEvent)
    (hPure : isPureAppendStmt stmt = true) :
    (execAppendStmt caps stmt events).all (checkAppendEvent caps) =
    events.all (checkAppendEvent caps) := by
  unfold isPureAppendStmt at hPure
  split at hPure <;> simp_all
  · rename_i builder value
    cases hInfo : builderInfo? caps builder with
    | none =>         simp [execAppendStmt, hInfo]
    | some info =>
        cases info with | mk expected nullable =>
        simp [execAppendStmt, hInfo, checkAppendEvent, List.all_append]
  · rename_i builder
    cases hInfo : builderInfo? caps builder with
    | none =>         simp [execAppendStmt, hInfo]
    | some info =>
        cases info with | mk ty nullable =>
        by_cases hNull : nullable
        · simp [execAppendStmt, hInfo, hNull, checkAppendEvent]
        · simp [execAppendStmt, hInfo, hNull]

theorem execAppendBody_events_preserved
    (caps : List Capability) (body : List Stmt) (events : List ModeledEvent)
    (hPure : isPureAppendBody body = true) :
    (execAppendBody caps body events).all (checkAppendEvent caps) =
    events.all (checkAppendEvent caps) := by
  induction body generalizing events with
  | nil => simp [execAppendBody]
  | cons stmt rest ih =>
      simp [isPureAppendBody] at hPure
      rcases hPure with ⟨hStmt, hRest⟩
      rw [execAppendBody]
      have hStep := execAppendStmt_checkEvent caps stmt events hStmt
      have hRest' := ih (execAppendStmt caps stmt events) hRest
      simpa [execAppendBody, hStep] using hRest'

theorem execAppendStmt_length_adds_at_most_one
    (caps : List Capability) (stmt : Stmt) (events : List ModeledEvent) :
    (execAppendStmt caps stmt events).length <= events.length + 1 := by
  unfold execAppendStmt
  cases stmt <;> simp
  · rename_i builder value
    cases h : builderInfo? caps builder <;> simp
  · rename_i builder
    cases h : builderInfo? caps builder <;> simp
    rename_i info; cases info; rename_i ty nullable
    split <;> simp

theorem execAppendStmt_length_bound
    (caps : List Capability) (stmt : Stmt) (events : List ModeledEvent) :
    (execAppendStmt caps stmt events).length <= 1 + events.length := by
  have h := execAppendStmt_length_adds_at_most_one caps stmt events
  omega

theorem execAppendBody_length_bound
    (caps : List Capability) (body : List Stmt) (events : List ModeledEvent) :
    (execAppendBody caps body events).length <= body.length + events.length := by
  induction body generalizing events with
  | nil => simp [execAppendBody]
  | cons stmt rest ih =>
      rw [execAppendBody]
      have hStep := execAppendStmt_length_bound caps stmt events
      have hRest := ih (execAppendStmt caps stmt events)
      simp at hStep hRest ⊢
      omega

theorem execAppendProgram_checkAppendTrace
    (p : Program)
    (hPure : isPureAppendBody p.body = true)
    (hRows : p.body.length <= p.maxRows) :
    checkAppendTrace p.capabilities p.maxRows (execAppendProgram p) = true := by
  unfold execAppendProgram
  have hEvents :
    (execAppendBody p.capabilities p.body []).all (checkAppendEvent p.capabilities) = true := by
    rw [execAppendBody_events_preserved p.capabilities p.body [] hPure]
    simp
  have hLength :
    (execAppendBody p.capabilities p.body []).length <= p.maxRows := by
    have hBound := execAppendBody_length_bound p.capabilities p.body []
    simp at hBound
    omega
  unfold checkAppendTrace
  simp [hEvents, hLength]

#eval IO.println correspondenceReport
