/-!
# Historical reads for one golemDB cell

Check the proof from the repository root with `(cd proofs && lake build History.Read)`.
This model uses Lean's standard library. The input lists net changes to one cell
in commit order. A commit that leaves the cell alone has no entry.
-/

namespace GolemDB.History

variable {α : Type}

structure Change (α : Type) where
  commit : Nat
  after : Option α  -- none means the cell is absent after this change

structure Preimage (α : Type) where
  commit : Nat
  before : Option α

structure History (α : Type) where
  live : Option α
  rows : List (Preimage α)

/-- Reference specification. Apply every write or deletion at or before the target. -/
def replayAt (target : Nat) (initial : Option α) : List (Change α) → Option α
  | [] => initial
  | c :: cs => replayAt target (if c.commit ≤ target then c.after else initial) cs

/-- At each change, store the old value and carry the new value into the next commit. -/
def buildHistory (initial : Option α) : List (Change α) → History α
  | [] => ⟨initial, []⟩
  | c :: cs =>
    let tail := buildHistory c.after cs
    { tail with rows := ⟨c.commit, initial⟩ :: tail.rows }

/-- The first qualifying row models CommitSet::first_after and its pre-image lookup. -/
def readAt (history : History α) (target : Nat) : Option α :=
  match history.rows.find? (fun row => target < row.commit) with
  | some row => row.before
  | none => history.live

private theorem replayAt_of_all_after (changes : List (Change α)) (initial : Option α)
    (target : Nat) (later : ∀ c ∈ changes, target < c.commit) :
    replayAt target initial changes = initial := by
  induction changes with
  | nil => rfl
  | cons c cs ih =>
    have future := later c (by simp)
    rw [replayAt, ite_eq_right (Nat.not_le_of_lt future)]
    exact ih (fun d hd => later d (List.mem_cons_of_mem _ hd))

private theorem readAt_cons (c : Change α) (cs : List (Change α)) (initial : Option α)
    (target : Nat) :
    readAt (buildHistory initial (c :: cs)) target =
      if target < c.commit then initial else readAt (buildHistory c.after cs) target := by
  by_cases future : target < c.commit <;> simp [buildHistory, readAt, future]

/-- For every ordered history of writes and deletions, the pre-image reader agrees
with forward replay. An initially absent cell is the special case initial = none. -/
theorem readAt_eq_replayAt (changes : List (Change α)) (initial : Option α) (target : Nat)
    (ordered : changes.Pairwise (fun a b => a.commit < b.commit)) :
    readAt (buildHistory initial changes) target = replayAt target initial changes := by
  induction changes generalizing initial with
  | nil => rfl
  | cons c cs ih =>
    obtain ⟨laterThanHead, tailOrdered⟩ := List.pairwise_cons.mp ordered
    rw [readAt_cons]
    by_cases future : target < c.commit
    · -- Replay skips this change and all later changes. The first pre-image is initial.
      rw [ite_eq_left future, replayAt, ite_eq_right (Nat.not_le_of_lt future)]
      exact (replayAt_of_all_after cs initial target
        (fun d hd => Nat.lt_trans future (laterThanHead d hd))).symm
    · -- Replay applies this change. Both sides continue from its new value.
      rw [ite_eq_right future, replayAt, ite_eq_left (Nat.le_of_not_gt future)]
      exact ih c.after tailOrdered

section Examples

private def changes : List (Change String) :=
  [⟨10, some "A"⟩, ⟨20, some "B"⟩, ⟨30, none⟩, ⟨40, some "C"⟩]

-- Try another target in the editor, e.g. #eval readAt (buildHistory none changes) 25
example : readAt (buildHistory none changes) 9 = none := by decide
example : readAt (buildHistory none changes) 10 = some "A" := by decide
example : readAt (buildHistory none changes) 25 = some "B" := by decide
example : readAt (buildHistory none changes) 30 = none := by decide
example : readAt (buildHistory none changes) 40 = some "C" := by decide

end Examples
end GolemDB.History
