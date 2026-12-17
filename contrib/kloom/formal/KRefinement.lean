/-
Accepted-run refinement for the pure-append fragment.

The independent chronological executor in LoomCore mirrors kloom.k's append
rules. These theorems relate successful Verified Lean executions to that
reference and transfer the existing safety invariants to its trace. They do
not prove general K/Lean equivalence, rejection parity, reads, loops, Rust,
or native execution. The correspondence with the actual K rules is manually
audited rather than mechanically extracted.
-/

import LoomCore

namespace KRefinement

theorem chargeStep_ok_events {p : Program} {s t : Machine p}
    (hExec : chargeStep s = .ok t) : t.events = s.events := by
  unfold chargeStep at hExec
  split at hExec
  · cases hExec
    rfl
  · contradiction

theorem emit_ok_events {p : Program} {s t : Machine p} {e : ModeledEvent}
    (hExec : emit s e = .ok t) :
    t.events = e :: s.events ∧ eventWellTyped p.capabilities e = true := by
  unfold emit at hExec
  split at hExec
  next hTyped =>
    split at hExec
    · split at hExec
      · cases hExec
        exact ⟨rfl, hTyped⟩
      · contradiction
    · contradiction
  · contradiction

theorem execStmt_pureAppend_events {p : Program} (stmt : Stmt) (s t : Machine p)
    (hPure : isPureAppendStmt stmt = true)
    (hExec : execStmt p stmt s = .ok t) :
    t.events.reverse = execAppendStmt p.capabilities stmt s.events.reverse := by
  unfold isPureAppendStmt at hPure
  split at hPure <;> simp_all
  · rename_i builder expr
    cases hTy : typeOfExpr? s.types expr with
    | none => simp [execStmt, hTy] at hExec
    | some ty =>
      simp only [execStmt, hTy] at hExec
      obtain ⟨hEvents, hTyped⟩ := emit_ok_events hExec
      cases hInfo : builderInfo? p.capabilities builder with
      | none => simp [eventWellTyped, hInfo] at hTyped
      | some info =>
        cases info with
        | mk expected nullable =>
          simp [eventWellTyped, hInfo] at hTyped
          simp [execAppendStmt, hInfo, hEvents, hTyped]
  · rename_i builder
    cases hInfo : builderInfo? p.capabilities builder with
    | none => simp [execStmt, hInfo] at hExec
    | some info =>
      cases info with
      | mk ty nullable =>
        simp only [execStmt, hInfo] at hExec
        obtain ⟨hEvents, hTyped⟩ := emit_ok_events hExec
        simp [eventWellTyped, hInfo] at hTyped
        simp [execAppendStmt, hInfo, hEvents, hTyped]

theorem execBody_pureAppend_events {p : Program} (body : List Stmt) (s t : Machine p)
    (hPure : isPureAppendBody body = true)
    (hExec : execBody p body s = .ok t) :
    t.events.reverse = execAppendBody p.capabilities body s.events.reverse := by
  induction body generalizing s t with
  | nil =>
    simp only [execBody, Except.ok.injEq] at hExec
    subst t
    rfl
  | cons stmt rest ih =>
    simp only [isPureAppendBody, Bool.and_eq_true] at hPure
    obtain ⟨hStmtPure, hRestPure⟩ := hPure
    simp only [execBody, bind, Except.bind] at hExec
    split at hExec
    · contradiction
    next charged hCharge =>
      split at hExec
      · contradiction
      next mid hStmtExec =>
        have hStmtEvents := execStmt_pureAppend_events stmt charged mid hStmtPure hStmtExec
        have hRestEvents := ih mid t hRestPure hExec
        rw [hStmtEvents, chargeStep_ok_events hCharge] at hRestEvents
        exact hRestEvents

theorem verified_pureAppend_equivalence (p : Program) (hVerified : Verified p)
    (hPure : isPureAppendBody p.body = true) :
    (execProgram p).status = .finished ∧
      (execProgram p).events = execAppendProgram p := by
  refine ⟨verified_program_finishes p hVerified, ?_⟩
  obtain ⟨hStatic, hClass⟩ := hVerified
  unfold classifyProgram? at hClass
  cases hRun : checkRun p with
  | error code => simp [hRun] at hClass
  | ok s =>
    have hBodyExec : execBody p p.body (initialMachine p) = .ok s := by
      have hRun' := hRun
      unfold checkRun at hRun'
      split at hRun'
      · contradiction
      · exact hRun'
    have hEvents := execBody_pureAppend_events p.body (initialMachine p) s hPure hBodyExec
    simpa [execProgram, hRun, execAppendProgram, initialMachine] using hEvents

theorem verified_pureAppend_reference_safe (p : Program) (hVerified : Verified p)
    (hPure : isPureAppendBody p.body = true) :
    (execAppendProgram p).all (eventWellTyped p.capabilities) = true ∧
      (execAppendProgram p).length ≤ p.eventLimit ∧
      ∀ b, (execAppendProgram p).countP (fun e => e.builder == b) ≤
        builderLimit p.capabilities b := by
  have hSafe := accepted_program_safe p hVerified
  have hEvents := (verified_pureAppend_equivalence p hVerified hPure).2
  rw [← hEvents]
  exact ⟨hSafe.2.2.1, hSafe.2.2.2.1, hSafe.2.2.2.2.2.1⟩

end KRefinement
