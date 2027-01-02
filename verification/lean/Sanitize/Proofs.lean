import Sanitize.Model

namespace Sanitize

theorem sanitizeFrom_safe (b : Bool) (l : List Char) :
    ∀ c ∈ sanitizeFrom b l, isUnsafe c = false := by
  fun_induction sanitizeFrom b l <;> intro d hd
  all_goals first
    | (rename_i ih; exact ih d hd)
    | skip
  · simp at hd
  · rcases List.mem_cons.mp hd with rfl | h
    · decide
    · rename_i ih; exact ih d h
  · rcases List.mem_cons.mp hd with rfl | h
    · simp_all
    · rename_i ih; exact ih d h

/-- The output of `sanitize` holds no unsafe character, at any input length. -/
theorem sanitize_safe (l : List Char) : ∀ c ∈ sanitize l, isUnsafe c = false :=
  sanitizeFrom_safe false l

/-- The output holds no ESC, C1 control, newline, carriage return or tab. -/
theorem sanitize_no_controls (l : List Char) :
    ∀ c ∈ sanitize l,
      c ≠ '\x1b' ∧ ¬(0x80 ≤ c.val ∧ c.val ≤ 0x9f) ∧ c ≠ '\n' ∧ c ≠ '\r' ∧ c ≠ '\t' := by
  intro c hc
  have h := sanitize_safe l c hc
  refine ⟨?_, ?_, ?_, ?_, ?_⟩
  · rintro rfl; revert h; decide
  · rintro ⟨h1, h2⟩
    have h3 : (0x7f : UInt32) ≤ c.val := UInt32.le_trans (by decide) h1
    simp [isUnsafe, isControl, h2, h3] at h
  all_goals rintro rfl; revert h; decide

theorem sanitizeFrom_of_safe (l : List Char) (hl : ∀ c ∈ l, isUnsafe c = false) :
    ∀ b, sanitizeFrom b l = l := by
  induction l with
  | nil => intro b; simp [sanitizeFrom]
  | cons c rest ih =>
    intro b
    have hc : isUnsafe c = false := hl c (by simp)
    have hrest := ih fun d hd => hl d (List.mem_cons_of_mem _ hd)
    have no : ∀ d : Char, isUnsafe d = true → c.val ≠ d.val := by
      intro d hd h
      rw [Char.ext h, hd] at hc
      cases hc
    have h1 : c.val ≠ 0x1b := no '\x1b' (by decide)
    have h2 : c.val ≠ 0x9b := no (Char.ofNat 0x9b) (by decide)
    have h3 : c.val ≠ 0x9d := no (Char.ofNat 0x9d) (by decide)
    have h4 : c.val ≠ 0x90 := no (Char.ofNat 0x90) (by decide)
    have h5 : c.val ≠ 0x98 := no (Char.ofNat 0x98) (by decide)
    have h6 : c.val ≠ 0x9e := no (Char.ofNat 0x9e) (by decide)
    have h7 : c.val ≠ 0x9f := no (Char.ofNat 0x9f) (by decide)
    have h8 : c ≠ '\n' := fun h => no '\n' (by decide) (by rw [h])
    have h9 : c ≠ '\r' := fun h => no '\r' (by decide) (by rw [h])
    have h10 : c ≠ '\t' := fun h => no '\t' (by decide) (by rw [h])
    unfold sanitizeFrom
    simp [h1, h2, h3, h4, h5, h6, h7, h8, h9, h10, hc, hrest]

theorem sanitize_idempotent (l : List Char) : sanitize (sanitize l) = sanitize l :=
  sanitizeFrom_of_safe _ (sanitize_safe l) false

/-- Safe text passes through, so the theorems above do not hold by dropping it all. -/
theorem sanitize_of_safe (l : List Char) (hl : ∀ c ∈ l, isUnsafe c = false) : sanitize l = l :=
  sanitizeFrom_of_safe l hl false

#print axioms sanitize_safe
#print axioms sanitize_no_controls
#print axioms sanitize_idempotent
#print axioms sanitize_of_safe

end Sanitize
