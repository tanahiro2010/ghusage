/-! Model of `sanitize_line` in `crates/ghusage-core/src/sanitize.rs`.
A Lean `Char` is a Unicode scalar value, like a Rust `char`. -/

namespace Sanitize

def isControl (c : Char) : Bool :=
  c.val ≤ 0x1f || (0x7f ≤ c.val && c.val ≤ 0x9f)

def isUnsafe (c : Char) : Bool :=
  isControl c
    || (0x202a ≤ c.val && c.val ≤ 0x202e) || (0x2066 ≤ c.val && c.val ≤ 0x2069)
    || c.val == 0x200e || c.val == 0x200f || c.val == 0x061c
    || c.val == 0x2028 || c.val == 0x2029
    || c.val == 0xfeff

/-- Returns the input left after a CSI sequence. -/
def skipCsi : List Char → List Char
  | [] => []
  | c :: rest =>
    if 0x40 ≤ c.val && c.val ≤ 0x7e then rest
    else if !(0x20 ≤ c.val && c.val ≤ 0x3f) then rest
    else skipCsi rest

/-- Returns the input left after a control string. -/
def skipString : List Char → List Char
  | [] => []
  | c :: rest =>
    if c.val == 0x07 || c.val == 0x9c then rest
    else if c.val == 0x1b then
      match rest with
      | '\\' :: rest' => rest'
      | _ => rest
    else skipString rest

def skipEscape : List Char → List Char
  | [] => []
  | c :: rest =>
    if c = '[' then skipCsi rest
    else if c ∈ [']', 'P', 'X', '^', '_'] then skipString rest
    else if c ∈ ['(', ')', '*', '+', '#', '%'] then rest.drop 1
    else rest

theorem skipCsi_length (l : List Char) : (skipCsi l).length ≤ l.length := by
  induction l with
  | nil => simp [skipCsi]
  | cons c rest ih =>
    unfold skipCsi
    repeat' split
    all_goals simp only [List.length_cons]; omega

theorem skipString_length (l : List Char) : (skipString l).length ≤ l.length := by
  induction l with
  | nil => simp [skipString]
  | cons c rest ih =>
    unfold skipString
    repeat' split
    all_goals simp only [List.length_cons] at *; omega

theorem skipEscape_length (l : List Char) : (skipEscape l).length ≤ l.length := by
  cases l with
  | nil => simp [skipEscape]
  | cons c rest =>
    have := skipCsi_length rest
    have := skipString_length rest
    simp only [skipEscape]
    iterate 2
      split
      · simp only [List.length_cons]; omega
    split <;> simp only [List.length_cons, List.length_drop] <;> omega

def sanitizeFrom (afterSpace : Bool) : List Char → List Char
  | [] => []
  | c :: rest =>
    if c.val == 0x1b then sanitizeFrom afterSpace (skipEscape rest)
    else if c.val == 0x9b then sanitizeFrom afterSpace (skipCsi rest)
    else if c.val == 0x9d || c.val == 0x90 || c.val == 0x98 || c.val == 0x9e || c.val == 0x9f then
      sanitizeFrom afterSpace (skipString rest)
    else if c = '\n' || c = '\r' || c = '\t' then
      if afterSpace then sanitizeFrom afterSpace rest
      else ' ' :: sanitizeFrom true rest
    else if isUnsafe c then sanitizeFrom afterSpace rest
    else c :: sanitizeFrom (c == ' ') rest
termination_by l => l.length
decreasing_by
  all_goals
    simp only [List.length_cons]
    first
      | omega
      | exact Nat.lt_succ_of_le (skipEscape_length _)
      | exact Nat.lt_succ_of_le (skipCsi_length _)
      | exact Nat.lt_succ_of_le (skipString_length _)

def sanitize (input : List Char) : List Char := sanitizeFrom false input

end Sanitize
