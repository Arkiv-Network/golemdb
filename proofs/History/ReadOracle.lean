import History.Read
import Lean.Data.Json

open GolemDB.History Lean

/-- One JSON request contains an array of commits. Each write is either an
integer (put) or null (delete). Target zero is the initially absent cell. -/
private def answers (commits : List (List (Option Nat))) : List (Option Nat) := Id.run do
  let mut changes : List (Change Nat) := []
  let mut current : Option Nat := none
  for (writes, i) in commits.zipIdx do
    let before := current
    for value in writes do
      current := value
    if current != before then
      changes := ⟨i + 1, current⟩ :: changes
  let ordered := changes.reverse
  return (List.range (commits.length + 1)).map (fun t => replayAt t none ordered)

def main : IO Unit := do
  let input ← IO.getStdin
  let output ← IO.getStdout
  repeat
    let line ← input.getLine
    if line.isEmpty then break
    match Json.parse line >>= fromJson? (α := List (List (Option Nat))) with
    | .error message => throw (IO.userError message)
    | .ok commits =>
      output.putStrLn (toJson (answers commits)).compress
      output.flush
