import Sanitize.Model

/-! Replays `cases.txt`, written from the Rust implementation, against the model.
Each line is `input>output`, both as space-separated hex code points. -/

def hexDigit (c : Char) : Option Nat :=
  if '0' ≤ c ∧ c ≤ '9' then some (c.toNat - '0'.toNat)
  else if 'a' ≤ c ∧ c ≤ 'f' then some (c.toNat - 'a'.toNat + 10)
  else none

def parseChar (word : List Char) : Option Char :=
  (word.foldlM (fun n c => (hexDigit c).map (n * 16 + ·)) 0).map Char.ofNat

def parseText (s : String) : Option (List Char) :=
  ((s.splitOn " ").filter (!·.isEmpty)).mapM (fun w => parseChar w.toList)

def main : IO UInt32 := do
  let lines := (← IO.FS.lines "cases.txt").filter (!·.isEmpty)
  let mut failed := 0
  for line in lines do
    let ok := match line.splitOn ">" with
      | [input, output] =>
        match parseText input, parseText output with
        | some i, some o => Sanitize.sanitize i == o
        | _, _ => false
      | _ => false
    unless ok do
      IO.eprintln s!"mismatch: {line}"
      failed := failed + 1
  IO.println s!"{lines.size} cases, {failed} mismatches"
  return if failed == 0 && lines.size > 0 then 0 else 1
