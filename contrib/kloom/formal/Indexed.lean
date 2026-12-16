/-
  Safety model for the local ranges in crates/loom-ir-core/src/indexed.rs
  and the row decoder in crates/loom-ffi/src/indexed_scan.rs. The caller
  supplies the measured file size and the dictionary extracted at bind.
  Nat calculations are checked against the target u64/u32 limits.
-/
namespace Indexed

def maxBytes : Nat := 64 * 1024 * 1024
def tableBytes : Nat := 8 + 256 * 8 + 256

structure Span where
  offset : Nat
  bytes : Nat
deriving Repr, DecidableEq

def Span.fits (s : Span) (file : Nat) : Bool :=
  decide (s.offset + s.bytes ≤ file ∧ file < 2^64)

/-- A projection can start part-way into a run and end on its last byte. -/
theorem projection_safe (s : Span) (file lo hi : Nat) (h : s.fits file = true)
    (ordered : lo ≤ hi) (last : hi ≤ s.bytes) :
    s.offset ≤ s.offset + lo ∧
    s.offset + lo + (hi - lo) ≤ file ∧ s.offset + hi < 2^64 := by
  simp [Span.fits] at h
  omega

def fixedOK (file start width count : Nat) : Bool :=
  decide (width > 0 ∧ width ≤ maxBytes ∧ count > 0 ∧ count < 2^32) &&
    (Span.mk start (width * count)).fits file

theorem fixed_window_safe (file start width count first take : Nat)
    (h : fixedOK file start width count = true) (range : first + take ≤ count) :
    start + first * width + take * width ≤ file ∧
    start + first * width + take * width < 2^64 := by
  simp [fixedOK, Span.fits] at h
  have bound := Nat.mul_le_mul_left width range
  rw [Nat.mul_add, Nat.mul_comm width first, Nat.mul_comm width take] at bound
  omega

/-- Split embeddings require a complete, bounded set of pieces. -/
def piecesOK (file width : Nat) (pieces : List Span) : Bool :=
  pieces.all (fun s => s.fits file && s.bytes > 0) &&
    decide ((pieces.map Span.bytes).sum = width ∧ width ≤ maxBytes)

theorem pieces_safe (file width : Nat) (pieces : List Span)
    (h : piecesOK file width pieces = true) :
    (∀ s ∈ pieces, s.offset + s.bytes ≤ file) ∧
    (pieces.map Span.bytes).sum = width ∧ width ≤ maxBytes := by
  simp [piecesOK, Span.fits] at h
  exact ⟨fun s hs => (h.1 s hs).1.1, h.2⟩

structure Run where
  data : Span
  table : Nat
  rows : Nat
  ends : List Nat
deriving Repr

-- The last endpoint is inclusive of all compressed bytes. Equal adjacent
-- endpoints encode an empty row. Nulls are represented in separate spans.
def orderedEnds (limit : Nat) : Nat → List Nat → Bool
  | prev, [] => prev == limit
  | prev, e :: es => decide (prev ≤ e ∧ e ≤ limit) && orderedEnds limit e es

def Run.valid (r : Run) (file : Nat) : Bool :=
  r.data.fits file && (Span.mk r.table tableBytes).fits file &&
  decide (r.data.bytes ≤ maxBytes ∧ r.rows > 0 ∧ r.rows < 2^32 ∧
          r.ends.length = r.rows) && orderedEnds r.data.bytes 0 r.ends

/-- Indexed endpoints imply a complete partition, including zero-byte rows. -/
def partition (limit : Nat) : Nat → List Nat → Prop
  | prev, [] => prev = limit
  | prev, e :: es => prev ≤ e ∧ e ≤ limit ∧ partition limit e es

theorem ends_sound (limit prev : Nat) (ends : List Nat)
    (h : orderedEnds limit prev ends = true) : partition limit prev ends := by
  induction ends generalizing prev with
  | nil => simpa [partition, orderedEnds] using h
  | cons e es ih =>
    simp [orderedEnds] at h
    exact ⟨h.1.1, h.1.2, ih e h.2⟩

theorem run_safe (r : Run) (file : Nat) (h : r.valid file = true) :
    r.table + tableBytes ≤ file ∧ r.data.offset + r.data.bytes ≤ file ∧
    r.ends.length = r.rows ∧ r.data.bytes ≤ maxBytes ∧
    partition r.data.bytes 0 r.ends := by
  simp [Run.valid, Span.fits] at h
  exact ⟨h.1.1.2.1, h.1.1.1.1, h.1.2.2.2.2, h.1.2.1, ends_sound _ _ _ h.2⟩

/-- For every actual pair of row endpoints, both the compressed read and
    its end address lie inside the bound file, without unsigned wrap. -/
theorem each_row_safe (d : Span) (file prev : Nat) (ends : List Nat)
    (fits : d.fits file = true) (h : partition d.bytes prev ends) :
    ∀ pair ∈ (prev :: ends).zip ends, pair.1 ≤ pair.2 ∧
      d.offset + pair.1 + (pair.2 - pair.1) ≤ file ∧ d.offset + pair.2 < 2^64 := by
  induction ends generalizing prev with
  | nil => simp
  | cons e es ih =>
    obtain ⟨order, bound, rest⟩ := h
    intro pair hp
    rcases List.mem_cons.mp hp with eq | tail
    · subst pair
      exact ⟨order, (projection_safe d file prev e fits order bound).2⟩
    · exact ih e rest pair tail

/-- The active count is a byte. Only the first count slots are populated.
    The length array follows those slots in the 2,312-byte Lance table. -/
theorem symbol_safe (r : Run) (file count code size : Nat)
    (h : r.valid file = true) (byte : count ≤ 255)
    (known : code < count) (sizeOK : 1 ≤ size ∧ size ≤ 8) :
    r.table + 8 + 8 * code + size ≤ r.table + 8 + 8 * count ∧
    r.table + 8 + 8 * count + code < file := by
  have fits := (run_safe r file h).1
  unfold tableBytes at fits
  omega

abbrev Dictionary := List (List UInt8)

/-- Model a row with a single pending-escape flag. The escape byte and
    its following literal must both belong to this row. -/
def token (dict : Dictionary) (escaped : Bool) (code : UInt8) :
    Option (Bool × List UInt8) :=
  if escaped then some (false, [code])
  else if code == 255 then some (true, [])
  else match dict[code.toNat]? with
    | none => none
    | some sym => if 1 ≤ sym.length ∧ sym.length ≤ 8 then some (false, sym) else none

theorem token_bound (dict : Dictionary) (esc next : Bool) (code : UInt8)
    (sym : List UInt8) (h : token dict esc code = some (next, sym)) : sym.length ≤ 8 := by
  unfold token at h
  split at h
  · cases h; simp
  split at h
  · cases h; decide
  split at h
  · contradiction
  split at h
  · cases h; omega
  · contradiction

/-- A successful non-escaped code identifies an existing, nonempty slot. -/
theorem symbol_known (dict : Dictionary) (code : UInt8) (next : Bool)
    (sym : List UInt8) (ordinary : code ≠ 255)
    (h : token dict false code = some (next, sym)) :
    code.toNat < dict.length ∧ dict[code.toNat]? = some sym ∧ 1 ≤ sym.length := by
  simp [token, ordinary] at h
  split at h
  · contradiction
  next value lookup =>
    split at h
    · cases h
      exact ⟨List.getElem?_eq_some_iff.mp lookup |>.choose, lookup, by omega⟩
    · contradiction

def decode (dict : Dictionary) : List UInt8 → Bool → Nat → Option (List UInt8)
  | [], escaped, _ => if escaped then none else some []
  | byte :: tail, escaped, budget =>
    match token dict escaped byte with
    | none => none
    | some (next, sym) =>
      if sym.length ≤ budget then
        (decode dict tail next (budget - sym.length)).map (sym ++ ·)
      else none

theorem decode_bound (dict : Dictionary) (codes out : List UInt8) (esc : Bool)
    (budget : Nat) (h : decode dict codes esc budget = some out) :
    out.length ≤ budget ∧ out.length ≤ 8 * codes.length := by
  induction codes generalizing out esc budget with
  | nil =>
    cases esc <;> simp [decode] at h
    subst out; simp
  | cons code rest ih =>
    rw [decode] at h
    split at h
    · contradiction
    next next sym ht =>
      split at h
      · obtain ⟨tail, run, rfl⟩ := Option.map_eq_some_iff.mp h
        have bounds := ih tail next _ run
        have width := token_bound dict esc next code sym ht
        simp only [List.length_append, List.length_cons]
        omega
      · contradiction

-- No pending escape can cross the boundary between calls for adjacent rows.
theorem dangling_escape (dict : Dictionary) (budget : Nat) :
    decode dict [255] false budget = none := by
  simp [decode, token]

def decodeRows (dict : Dictionary) : List (List UInt8) → Nat → Option (List (List UInt8))
  | [], _ => some []
  | row :: rows, budget => do
    let value ← decode dict row false budget
    let rest ← decodeRows dict rows (budget - value.length)
    return value :: rest

theorem rows_bound (dict : Dictionary) (rows out : List (List UInt8)) (budget : Nat)
    (h : decodeRows dict rows budget = some out) :
    out.length = rows.length ∧ (out.map List.length).sum ≤ budget := by
  induction rows generalizing out budget with
  | nil =>
    simp [decodeRows] at h
    subst out; simp
  | cons row rows ih =>
    simp only [decodeRows, bind, Option.bind] at h
    split at h
    · contradiction
    next value hv =>
      dsimp only at h
      split at h
      · contradiction
      next tail hr =>
        cases h
        obtain ⟨n, lim⟩ := ih tail _ hr
        have head := (decode_bound dict row value false _ hv).1
        simp [n]
        omega

def splitRows (codes : List UInt8) (ends : List Nat) : List (List UInt8) :=
  ((0 :: ends).zip ends).map fun (lo, hi) => (codes.drop lo).take (hi - lo)

/-- The codes argument is exactly the data span read from the pinned file.
    The dictionary argument contains the active symbols in table order.
    Account for values already appended to this DuckDB column window. -/
def decodeRun (r : Run) (file : Nat) (dict : Dictionary)
    (codes : List UInt8) (used : Nat) : Option (List (List UInt8)) :=
  if r.valid file && codes.length == r.data.bytes && dict.length ≤ 255 &&
      dict.all (fun sym => decide (1 ≤ sym.length ∧ sym.length ≤ 8)) &&
      used ≤ maxBytes then
    decodeRows dict (splitRows codes r.ends) (maxBytes - used)
  else none

theorem run_output_safe (r : Run) (file : Nat) (dict : Dictionary)
    (codes : List UInt8) (used : Nat) (out : List (List UInt8))
    (h : decodeRun r file dict codes used = some out) :
    out.length = r.rows ∧ used + (out.map List.length).sum ≤ maxBytes ∧
    used + (out.map List.length).sum < 2^31 ∧
    (∀ pair ∈ (0 :: r.ends).zip r.ends,
      pair.1 ≤ pair.2 ∧ pair.2 ≤ codes.length ∧
      r.data.offset + pair.1 + (pair.2 - pair.1) ≤ file) := by
  unfold decodeRun at h
  split at h
  next checks =>
    simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at checks
    obtain ⟨⟨⟨⟨valid, size⟩, _⟩, _⟩, room⟩ := checks
    obtain ⟨n, lim⟩ := rows_bound _ _ _ _ h
    obtain ⟨_, _, count, _, ordered⟩ := run_safe _ _ valid
    have fits : r.data.fits file = true := by
      simp only [Run.valid, Bool.and_eq_true] at valid
      exact valid.1.1.1
    constructor
    · simpa [splitRows, List.length_zip, count] using n
    refine ⟨by omega, ?_, ?_⟩
    · unfold maxBytes at *
      omega
    · intro pair mem
      obtain ⟨lo, safe, _⟩ := each_row_safe _ _ _ _ fits ordered pair mem
      have endpoint : ∀ last prev ends, partition last prev ends →
          ∀ e ∈ ends, e ≤ last := by
        intro last prev ends
        induction ends generalizing prev with
        | nil => simp
        | cons head rest ih =>
          intro ok e he
          rcases List.mem_cons.mp he with eq | tail
          · exact eq ▸ ok.2.1
          · exact ih head ok.2.2 e tail
      exact ⟨lo, size.symm ▸ endpoint _ _ _ ordered pair.2 (List.of_mem_zip mem).2, safe⟩
  · contradiction

-- At a row boundary a trailing escape cannot borrow the next row's first byte.
example : decodeRows [[97,98]] [[255], [0]] maxBytes = none := by decide
example : decodeRows [[97,98]] [[0], [0]] 3 = none := by decide
example : decodeRows [[97,98]] [[0], [0]] 4 = some [[97,98],[97,98]] := by decide

end Indexed
