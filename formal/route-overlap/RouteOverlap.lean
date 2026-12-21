import Std

namespace RouteOverlap

abbrev Bytes := List UInt8

inductive Segment where
  | literal (bytes : Bytes)
  | capture (bytes : Bytes)
  | wildcard (bytes : Bytes)

abbrev Parts := List Segment
abbrev Parse := String → Option Parts

/- The unchanged witness builder takes over at the first nonliteral pair
   or end of either list. It sees every byte assembled so far. -/
abbrev Finish := Bytes → Parts → Parts → Option Bytes

def witness (finish : Finish) (acc : Bytes) : Parts → Parts → Option Bytes
  | .literal a :: xs, .literal b :: ys =>
    if a = b then witness finish (acc ++ 47 :: a) xs ys else none
  | xs, ys => finish acc xs ys

def different : Parts → Parts → Bool
  | .literal a :: xs, .literal b :: ys =>
    if a = b then different xs ys else true
  | _, _ => false

theorem different_disjoint (finish : Finish) (xs ys : Parts) (acc : Bytes)
    (diff : different xs ys = true) : witness finish acc xs ys = none := by
  induction xs generalizing ys acc with
  | nil => simp [different] at diff
  | cons x xs ih =>
    cases ys with
    | nil => simp [different] at diff
    | cons y ys =>
      cases x <;> cases y <;> simp [different] at diff
      rename_i a b
      by_cases same : a = b
      · simp [same] at diff
        simpa [witness, same] using ih ys (acc ++ 47 :: b) diff
      · simp [witness, same]

def screened (finish : Finish) (xs ys : Parts) : Option Bytes :=
  if different xs ys then none else witness finish [] xs ys

theorem screened_eq (finish : Finish) (xs ys : Parts) :
    screened finish xs ys = witness finish [] xs ys := by
  unfold screened
  split
  · exact (different_disjoint _ _ _ _ ‹_›).symm
  · rfl

inductive Conflict where
  | groups (first second : String)
  | inventory (group : String)

structure Group (α : Type) where
  name : String
  guarded : List α
  declared : List (List α)

structure Pair (α : Type) where
  reason : Conflict
  left : α
  right : α

variable {α β : Type}

def Group.routes (g : Group α) : List α := g.declared.flatten ++ g.guarded

def Group.map (f : α → β) (g : Group α) : Group β :=
  ⟨g.name, g.guarded.map f, g.declared.map (List.map f)⟩

def Pair.map (f : α → β) (p : Pair α) : Pair β :=
  ⟨p.reason, f p.left, f p.right⟩

def pairs (reason : Conflict) (left right : List α) : List (Pair α) :=
  left.flatMap fun a => right.map fun b => ⟨reason, a, b⟩

def across : List (Group α) → List (Pair α)
  | [] => []
  | g :: gs =>
    (gs.flatMap fun h => pairs (.groups g.name h.name) g.routes h.routes) ++ across gs

def within (name : String) (guarded : List α) : List (List α) → List (Pair α)
  | [] => []
  | d :: ds =>
    pairs (.inventory name) d guarded ++
    (ds.flatMap fun other => pairs (.inventory name) d other) ++ within name guarded ds

/-- Order is observable. A cross-group error has priority over an internal
    conflict, and each declaration is checked against guarded routes first. -/
def plan (groups : List (Group α)) : List (Pair α) :=
  across groups ++ groups.flatMap fun g => within g.name g.guarded g.declared

theorem routes_map (f : α → β) (g : Group α) :
    (g.map f).routes = g.routes.map f := by
  simp only [Group.map, Group.routes, List.map_append, List.map_flatten]

theorem pairs_map (f : α → β) (why : Conflict) (xs ys : List α) :
    pairs why (xs.map f) (ys.map f) = (pairs why xs ys).map (Pair.map f) := by
  simp only [pairs, List.flatMap_map, List.map_flatMap, List.map_map, Function.comp_def, Pair.map]

theorem across_map (f : α → β) (groups : List (Group α)) :
    across (groups.map (Group.map f)) = (across groups).map (Pair.map f) := by
  induction groups with
  | nil => rfl
  | cons g gs ih =>
    simp only [across, List.map_cons, List.map_append, List.flatMap_map, List.map_flatMap,
      ih, routes_map, pairs_map]
    rfl

theorem within_map (f : α → β) (name : String) (guarded : List α) (ds : List (List α)) :
    within name (guarded.map f) (ds.map (List.map f)) =
      (within name guarded ds).map (Pair.map f) := by
  induction ds with
  | nil => rfl
  | cons d ds ih =>
    simp only [within, List.map_cons, List.map_append, List.flatMap_map,
      List.map_flatMap, ih, pairs_map]

theorem plan_map (f : α → β) (groups : List (Group α)) :
    plan (groups.map (Group.map f)) = (plan groups).map (Pair.map f) := by
  simp only [plan, across_map, List.map_append, List.flatMap_map, List.map_flatMap,
    Group.map, within_map]

structure Route where
  path : String
  parsed : Option Parts

def prepare (parse : Parse) (path : String) : Route := ⟨path, parse path⟩

inductive Decision where
  | unknown
  | disjoint
  | candidate (bytes : Bytes)

structure Observation where
  pair : Pair String
  decision : Decision

def classify (build : Parts → Parts → Option Bytes) : Option Parts → Option Parts → Decision
  | some xs, some ys =>
    match build xs ys with
    | some path => .candidate path
    | none => .disjoint
  | _, _ => .unknown

/-- Parse both original paths on every pair and assemble a witness when possible. -/
def inspect (parse : Parse) (finish : Finish) (p : Pair String) : Observation :=
  ⟨p, classify (witness finish []) (parse p.left) (parse p.right)⟩

def reference (parse : Parse) (finish : Finish) (groups : List (Group String)) :
    List Observation :=
  (plan groups).map (inspect parse finish)

def comparePrepared (finish : Finish) (p : Pair Route) : Observation :=
  ⟨p.map Route.path, classify (screened finish) p.left.parsed p.right.parsed⟩

theorem single_pair (parse : Parse) (finish : Finish) (p : Pair String) :
    comparePrepared finish (p.map (prepare parse)) = inspect parse finish p := by
  have same : screened finish = witness finish [] := funext fun xs =>
    funext fun ys => screened_eq finish xs ys
  unfold comparePrepared
  rw [same]
  rfl

/-- In Rust the prepared field is evaluated only if a comparison reaches it.
    Preparation is pure, so laziness does not change the stored value. -/
def fast (parse : Parse) (finish : Finish) (groups : List (Group String)) :
    List Observation :=
  let prepared := groups.map (Group.map (prepare parse))
  (plan prepared).map (comparePrepared finish)

theorem trace_eq (parse : Parse) (finish : Finish) (groups : List (Group String)) :
    fast parse finish groups = reference parse finish groups := by
  unfold fast reference
  simp only [plan_map, List.map_map, Function.comp_def, single_pair]

/- Confirmation includes UTF-8 conversion, request construction and both
   native router checks. An unusable witness is treated conservatively. -/
abbrev Confirm := String → String → Bytes → Bool

def firstConflict (confirm : Confirm) (observations : List Observation) : Option Conflict :=
  observations.findSome? fun o =>
    match o.decision with
    | .unknown => some o.pair.reason
    | .disjoint => none
    | .candidate bytes =>
      if confirm o.pair.left o.pair.right bytes then some o.pair.reason else none

theorem equivalent (parse : Parse) (finish : Finish) (confirm : Confirm)
    (groups : List (Group String)) :
    firstConflict confirm (fast parse finish groups) =
      firstConflict confirm (reference parse finish groups) := by
  rw [trace_eq]

/-- A cross-group conflict always wins over any within-group conflict. -/
theorem across_before_within (parse : Parse) (finish : Finish) (confirm : Confirm)
    (groups : List (Group String)) (conflict : Conflict)
    (h : firstConflict confirm ((across groups).map (inspect parse finish)) = some conflict) :
    firstConflict confirm (fast parse finish groups) = some conflict := by
  rw [trace_eq]
  unfold reference plan firstConflict at *
  rw [List.map_append, List.findSome?_append]
  simp [h]

/-- The fast representation has one parse slot per input occurrence,
    even when the pair traversal would use it many times. -/
theorem slots (parse : Parse) (groups : List (Group String)) :
    ((groups.map (Group.map (prepare parse))).flatMap Group.routes).length =
      (groups.flatMap Group.routes).length := by
  have entries : (groups.map (Group.map (prepare parse))).flatMap Group.routes =
      (groups.flatMap Group.routes).map (prepare parse) := by
    simp only [List.flatMap_map, List.map_flatMap, routes_map]
  rw [entries, List.length_map]

/-- info: 'RouteOverlap.screened_eq' depends on axioms: [propext] -/
#guard_msgs in
#print axioms screened_eq

/-- info: 'RouteOverlap.plan_map' depends on axioms: [propext, Quot.sound] -/
#guard_msgs in
#print axioms plan_map

/-- info: 'RouteOverlap.trace_eq' depends on axioms: [propext, Quot.sound] -/
#guard_msgs in
#print axioms trace_eq

/-- info: 'RouteOverlap.equivalent' depends on axioms: [propext, Quot.sound] -/
#guard_msgs in
#print axioms equivalent

/-- info: 'RouteOverlap.across_before_within' depends on axioms: [propext, Quot.sound] -/
#guard_msgs in
#print axioms across_before_within

/-- info: 'RouteOverlap.slots' depends on axioms: [propext, Quot.sound] -/
#guard_msgs in
#print axioms slots

end RouteOverlap
