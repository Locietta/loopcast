import Init

/-! Integer model of video/ladder.rs. Time is measured in milliseconds.
    The fit function is arbitrary but fixed across codec changes. -/
namespace LoopcastProofs.VideoLadder

inductive VideoCodec where
  | H264 | Hevc | Av1

def codecBitrateScalePct : VideoCodec → Nat
  | .H264 => 100
  | .Hevc => 78
  | .Av1 => 65

abbrev Size := Nat × Nat
abbrev FitSize := Size → Size → Size

def lowerCaps : List Size := [(2560, 1440), (1920, 1080), (1280, 720)]
def minPixelReductionPct : Nat := 20
def bpsPerPixel30X100 : Nat := 75
def bpsPerPixel60X100 : Nat := 155
def maxDowngradePct : Nat := 85
def upgradeMultiplierPct : Nat := 135
def downgradeHoldMs : Nat := 4000
def upgradeHoldMs : Nat := 10000
def upgradeDipGraceMs : Nat := 750
def u32Max : Nat := 4294967295

structure Geometry where
  width : Nat
  height : Nat
  fps : Nat

structure QualityTier extends Geometry where
  downgradeBelowBps : Nat
  upgradeAboveBps : Nat

def spatialSteps (fitSize : FitSize) (base : Geometry) : Nat → List Size → List Geometry
  | _, [] => []
  | prev, cap :: caps =>
    let size := fitSize (base.width, base.height) cap
    let pixels := size.1 * size.2
    if (size.1 < base.width ∨ size.2 < base.height) ∧
        pixels * 100 ≤ prev * (100 - minPixelReductionPct) then
      ⟨size.1, size.2, min base.fps 30⟩ :: spatialSteps fitSize base pixels caps
    else
      spatialSteps fitSize base prev caps

def buildRawTiers (fitSize : FitSize) (base : Geometry) : List Geometry :=
  let rest := spatialSteps fitSize base (base.width * base.height) lowerCaps
  base :: (if base.fps > 30 then { base with fps := 30 } :: rest else rest)

-- Thread the previous accepted pixel count through every adjacent spatial step.
def Shrinking (base : Geometry) : Nat → List Geometry → Prop
  | _, [] => True
  | prev, g :: gs =>
    (g.width < base.width ∨ g.height < base.height) ∧
    g.width * g.height * 100 ≤ prev * 80 ∧ Shrinking base (g.width * g.height) gs

theorem spatial_steps_shrink_pixels (fitSize : FitSize) (base : Geometry)
    (prev : Nat) (caps : List Size) :
    Shrinking base prev (spatialSteps fitSize base prev caps) := by
  induction caps generalizing prev with
  | nil => trivial
  | cons cap caps ih =>
    simp only [spatialSteps]
    split
    · next h => exact ⟨h.1, h.2, ih _⟩
    · exact ih _

def downgradeCap (maxBitrate : Nat) : Nat := maxBitrate * maxDowngradePct / 100

def makeTier (maxBitrate : Nat) (codec : VideoCodec) (bottom : Bool) (g : Geometry) :
    QualityTier :=
  let rate := if g.fps > 30 then bpsPerPixel60X100 else bpsPerPixel30X100
  let raw := min u32Max (g.width * g.height * rate * codecBitrateScalePct codec / 10000)
  let down := if bottom then 0 else min raw (downgradeCap maxBitrate)
  ⟨g, down, min (down * upgradeMultiplierPct / 100) maxBitrate⟩

def priceTiers (cap : Nat) (c : VideoCodec) : List Geometry → List QualityTier
  | [] => []
  | g :: gs => makeTier cap c gs.isEmpty g :: priceTiers cap c gs

-- Keep the immutable construction inputs instead of duplicating their derived
-- vector. This makes inconsistent shapes unrepresentable, even after revert.
structure QualityLadder where
  fitSize : FitSize
  base : Geometry
  maxBitrate : Nat
  codec : VideoCodec
  current : Nat := 0
  belowSince : Option Nat := none
  aboveSince : Option Nat := none
  aboveDipSince : Option Nat := none

def QualityLadder.tiers (l : QualityLadder) : List QualityTier :=
  priceTiers l.maxBitrate l.codec (buildRawTiers l.fitSize l.base)

def newForCodec (fitSize : FitSize) (base : Geometry) (maxBitrate : Nat)
    (codec : VideoCodec) : QualityLadder :=
  { fitSize, base, maxBitrate, codec }

theorem tiers_nonempty (l : QualityLadder) : l.tiers ≠ [] := by
  simp only [QualityLadder.tiers, buildRawTiers, priceTiers, ne_eq, not_false_eq_true,
    List.cons_ne_nil]

theorem tiers_head_is_base (l : QualityLadder) :
    l.tiers[0]?.map QualityTier.toGeometry = some l.base := rfl

private theorem price_shape (cap : Nat) (c : VideoCodec) (gs : List Geometry) :
    (priceTiers cap c gs).map QualityTier.toGeometry = gs := by
  induction gs with
  | nil => rfl
  | cons g gs ih => rw [priceTiers, List.map_cons, ih]; rfl

theorem tiers_shape (l : QualityLadder) :
    l.tiers.map QualityTier.toGeometry = buildRawTiers l.fitSize l.base :=
  price_shape _ _ _

private theorem spatial_head_ne_base (fitSize : FitSize) (base : Geometry)
    (prev : Nat) (caps : List Size) :
    (spatialSteps fitSize base prev caps)[0]? ≠ some { base with fps := 30 } := by
  have shrinks := spatial_steps_shrink_pixels fitSize base prev caps
  cases he : spatialSteps fitSize base prev caps with
  | nil => simp
  | cons g gs =>
    intro h
    have eq : g = { base with fps := 30 } := Option.some.inj h
    rw [he] at shrinks
    subst g
    simp [Shrinking] at shrinks

theorem fps_step_inserted_iff (l : QualityLadder) :
    l.tiers[1]?.map QualityTier.toGeometry = some { l.base with fps := 30 } ↔
    l.base.fps > 30 := by
  rw [← List.getElem?_map, tiers_shape]
  simp only [buildRawTiers, List.getElem?_cons_succ]
  split
  · next h => exact iff_of_true rfl h
  · next h => exact iff_of_false (spatial_head_ne_base _ _ _ _) h

private theorem last_zero (cap : Nat) (c : VideoCodec) (g : Geometry) (gs : List Geometry) :
    (priceTiers cap c (g :: gs)).getLast?.map QualityTier.downgradeBelowBps = some 0 := by
  induction gs generalizing g with
  | nil => rfl
  | cons x xs ih =>
    rw [priceTiers, priceTiers, List.getLast?_cons_cons]
    exact ih x

theorem bottom_tier_downgrade_zero (l : QualityLadder) :
    l.tiers.getLast?.map QualityTier.downgradeBelowBps = some 0 :=
  last_zero _ _ l.base _

private theorem price_bounds (cap : Nat) (c : VideoCodec) (gs : List Geometry)
    (t : QualityTier) (ht : t ∈ priceTiers cap c gs) :
    t.downgradeBelowBps ≤ downgradeCap cap ∧ t.upgradeAboveBps ≤ cap := by
  induction gs with
  | nil => simp [priceTiers] at ht
  | cons g gs ih =>
    rw [priceTiers, List.mem_cons] at ht
    rcases ht with rfl | h
    · refine ⟨?_, Nat.min_le_right _ _⟩
      simp only [makeTier]
      split
      · exact Nat.zero_le _
      · exact Nat.min_le_right _ _
    · exact ih h

theorem downgrade_capped_at_85_pct (l : QualityLadder) (t : QualityTier) (ht : t ∈ l.tiers) :
    t.downgradeBelowBps ≤ l.maxBitrate * 85 / 100 :=
  (price_bounds _ _ _ t ht).1

theorem upgrade_capped_at_max (l : QualityLadder) (t : QualityTier) (ht : t ∈ l.tiers) :
    t.upgradeAboveBps ≤ l.maxBitrate :=
  (price_bounds _ _ _ t ht).2

theorem codec_scale_monotone :
    codecBitrateScalePct .Av1 ≤ codecBitrateScalePct .Hevc ∧
    codecBitrateScalePct .Hevc ≤ codecBitrateScalePct .H264 := by decide

def downgradeAt (tiers : List QualityTier) (i : Nat) : Nat :=
  (tiers[i]?.map QualityTier.downgradeBelowBps).getD 0

def upgradeAt (tiers : List QualityTier) (i : Nat) : Nat :=
  (tiers[i]?.map QualityTier.upgradeAboveBps).getD 0

private theorem price_mono {a b : Nat} {c d : VideoCodec}
    (hc : codecBitrateScalePct c ≤ codecBitrateScalePct d) (hab : a ≤ b)
    (gs : List Geometry) (i : Nat) :
    downgradeAt (priceTiers a c gs) i ≤ downgradeAt (priceTiers b d gs) i := by
  induction gs generalizing i with
  | nil => exact Nat.le_refl _
  | cons g gs ih =>
    cases i with
    | succ i => exact ih i
    | zero =>
      change (makeTier a c gs.isEmpty g).downgradeBelowBps ≤
        (makeTier b d gs.isEmpty g).downgradeBelowBps
      have raw := Nat.mul_le_mul_left
        (g.width * g.height * (if g.fps > 30 then bpsPerPixel60X100 else bpsPerPixel30X100)) hc
      have cap := Nat.mul_le_mul_right maxDowngradePct hab
      simp only [makeTier, downgradeCap]
      split <;> omega

theorem codec_downgrade_monotone (fitSize : FitSize) (base : Geometry)
    {a b c : Nat} (hab : a ≤ b) (hbc : b ≤ c) (i : Nat) :
    let av1 := newForCodec fitSize base a .Av1
    let hevc := newForCodec fitSize base b .Hevc
    let h264 := newForCodec fitSize base c .H264
    downgradeAt av1.tiers i ≤ downgradeAt hevc.tiers i ∧
    downgradeAt hevc.tiers i ≤ downgradeAt h264.tiers i :=
  ⟨price_mono codec_scale_monotone.1 hab _ i, price_mono codec_scale_monotone.2 hbc _ i⟩

def clearTimers (l : QualityLadder) : QualityLadder :=
  { l with belowSince := none, aboveSince := none, aboveDipSince := none }

def revert (l : QualityLadder) (index : Nat) : QualityLadder :=
  { clearTimers l with current := min index (l.tiers.length - 1) }

def switchCodec (l : QualityLadder) (maxBitrate : Nat) (codec : VideoCodec) : QualityLadder :=
  revert (newForCodec l.fitSize l.base maxBitrate codec) l.current

theorem switch_codec_preserves_shape_and_index (l : QualityLadder) (cap : Nat) (c : VideoCodec)
    (valid : l.current < l.tiers.length) :
    let next := switchCodec l cap c
    next.current = l.current ∧
    next.tiers.map QualityTier.toGeometry = l.tiers.map QualityTier.toGeometry ∧
    next.belowSince = none ∧ next.aboveSince = none ∧ next.aboveDipSince = none := by
  let fresh := newForCodec l.fitSize l.base cap c
  have shape : fresh.tiers.map QualityTier.toGeometry = l.tiers.map QualityTier.toGeometry := by
    rw [tiers_shape, tiers_shape]
    rfl
  have len := congrArg List.length shape
  simp only [List.length_map] at len
  exact ⟨Nat.min_eq_left (show l.current ≤ fresh.tiers.length - 1 by omega), shape, rfl, rfl, rfl⟩

abbrev Evaluation := QualityLadder × Option QualityTier

def stepTo (l : QualityLadder) (i : Nat) : Evaluation :=
  ({ clearTimers l with current := i }, l.tiers[i]?)

def belowThreshold (l : QualityLadder) (bps : Nat) : Prop :=
  l.current + 1 < l.tiers.length ∧ bps < downgradeAt l.tiers l.current

def aboveThreshold (l : QualityLadder) (bps : Nat) : Prop :=
  0 < l.current ∧ upgradeAt l.tiers (l.current - 1) ≤ bps

instance (l : QualityLadder) (bps : Nat) : Decidable (belowThreshold l bps) := by
  unfold belowThreshold
  infer_instance

instance (l : QualityLadder) (bps : Nat) : Decidable (aboveThreshold l bps) := by
  unfold aboveThreshold
  infer_instance

def trackDowngrade (l : QualityLadder) (now : Nat) : Evaluation :=
  let since := l.belowSince.getD now
  if downgradeHoldMs ≤ now - since then stepTo l (l.current + 1)
  else ({ clearTimers l with belowSince := some since }, none)

def recoverySince (l : QualityLadder) (now : Nat) : Nat :=
  if upgradeDipGraceMs ≤ now - l.aboveDipSince.getD now then now
  else l.aboveSince.getD now

def trackUpgrade (l : QualityLadder) (now : Nat) : Evaluation :=
  let since := recoverySince l now
  if upgradeHoldMs ≤ now - since then stepTo l (l.current - 1)
  else ({ clearTimers l with aboveSince := some since }, none)

def trackDeadband (l : QualityLadder) (now : Nat) : QualityLadder :=
  if l.aboveSince.isSome then
    let dip := l.aboveDipSince.getD now
    if upgradeDipGraceMs ≤ now - dip then clearTimers l
    else { l with belowSince := none, aboveDipSince := some dip }
  else { l with belowSince := none }

def evaluate (l : QualityLadder) (nowMs targetBps : Nat) (idle : Bool) : Evaluation :=
  if idle = true ∨ targetBps = 0 then (clearTimers l, none)
  else if belowThreshold l targetBps then trackDowngrade l nowMs
  else if aboveThreshold l targetBps then trackUpgrade l nowMs
  else (trackDeadband l nowMs, none)

theorem evaluate_idle_or_zero_resets_timers (l : QualityLadder) (now bps : Nat) (idle : Bool)
    (paused : idle = true ∨ bps = 0) :
    evaluate l now bps idle = (clearTimers l, none) := by
  rw [evaluate, ite_eq_left paused]

-- A step changes only the cursor and timers. Retain the triggering condition
-- on each movement so bounds and healthy-link safety share one case analysis.
private theorem movement (l : QualityLadder) (now bps : Nat) (idle : Bool) :
    let next := (evaluate l now bps idle).1
    next.maxBitrate = l.maxBitrate ∧ next.tiers = l.tiers ∧
    (next.current = l.current ∨
      (belowThreshold l bps ∧ next.current = l.current + 1) ∨
      (aboveThreshold l bps ∧ next.current = l.current - 1)) := by
  simp only [evaluate, trackDowngrade, trackUpgrade, trackDeadband]
  split
  · exact ⟨rfl, rfl, .inl rfl⟩
  split
  · next low =>
      split
      · exact ⟨rfl, rfl, .inr (.inl ⟨low, rfl⟩)⟩
      · exact ⟨rfl, rfl, .inl rfl⟩
  split
  · next high =>
      split
      · exact ⟨rfl, rfl, .inr (.inr ⟨high, rfl⟩)⟩
      · exact ⟨rfl, rfl, .inl rfl⟩
  split
  · split <;> exact ⟨rfl, rfl, .inl rfl⟩
  · exact ⟨rfl, rfl, .inl rfl⟩

theorem evaluate_step_bounded (l : QualityLadder) (now bps : Nat) (idle : Bool)
    (valid : l.current < l.tiers.length) :
    let next := (evaluate l now bps idle).1
    next.current < next.tiers.length ∧ next.current ≤ l.current + 1 ∧
    l.current ≤ next.current + 1 := by
  obtain ⟨_, same, cases⟩ := movement l now bps idle
  dsimp only
  rw [same]
  unfold belowThreshold at cases
  omega

theorem healthy_link_never_downgrades (l : QualityLadder) (now bps : Nat) (idle : Bool)
    (healthy : l.maxBitrate * 85 / 100 ≤ bps) :
    (evaluate l now bps idle).1.current ≤ l.current := by
  rcases (movement l now bps idle).2.2 with stay | ⟨low, _⟩ | ⟨_, up⟩
  · exact Nat.le_of_eq stay
  · obtain ⟨room, low⟩ := low
    have valid : l.current < l.tiers.length := by omega
    have bound := downgrade_capped_at_85_pct l _ (List.getElem_mem valid)
    rw [downgradeAt, List.getElem?_eq_getElem valid] at low
    exact False.elim (Nat.not_lt_of_ge (Nat.le_trans bound healthy) low)
  · omega

theorem full_budget_never_downgrades (l : QualityLadder) (now : Nat) (idle : Bool) :
    (evaluate l now l.maxBitrate idle).1.current ≤ l.current :=
  healthy_link_never_downgrades l now _ idle (by omega)

structure Sample where
  nowMs : Nat
  targetBps : Nat
  idle : Bool

def runSamples (l : QualityLadder) (samples : List Sample) : QualityLadder :=
  samples.foldl (fun s x => (evaluate s x.nowMs x.targetBps x.idle).1) l

theorem healthy_sequence_stays_at_base (l : QualityLadder) (samples : List Sample)
    (base : l.current = 0)
    (healthy : ∀ x ∈ samples, l.maxBitrate * 85 / 100 ≤ x.targetBps) :
    (runSamples l samples).current = 0 := by
  induction samples generalizing l with
  | nil => exact base
  | cons x xs ih =>
    let next := (evaluate l x.nowMs x.targetBps x.idle).1
    have step : next.current ≤ l.current :=
      healthy_link_never_downgrades l _ _ _ (healthy x (by simp))
    apply ih next (by omega)
    intro y hy
    have cap : next.maxBitrate = l.maxBitrate := (movement l _ _ _).1
    rw [cap]
    exact healthy y (List.mem_cons_of_mem _ hy)

theorem downgrade_hold_exact (l : QualityLadder) (now bps : Nat) (active : bps ≠ 0)
    (room : l.current + 1 < l.tiers.length)
    (low : bps < downgradeAt l.tiers l.current) :
    let since := l.belowSince.getD now
    let result := evaluate l now bps false
    (now - since < 4000 →
      result = ({ clearTimers l with belowSince := some since }, none)) ∧
    (4000 ≤ now - since →
      result = ({ clearTimers l with current := l.current + 1 }, some l.tiers[l.current + 1])) := by
  have down : belowThreshold l bps := ⟨room, low⟩
  simp only [evaluate, Bool.false_eq_true, active, or_self, ↓reduceIte, down,
    trackDowngrade, downgradeHoldMs, stepTo, List.getElem?_eq_getElem room]
  constructor
  · intro early
    rw [ite_eq_right (Nat.not_le_of_lt early)]
  · intro late
    rw [ite_eq_left late]

-- Establish that the priority of the downgrade branch cannot mask an upgrade.
private def loadUnits (g : Geometry) : Nat :=
  g.width * g.height * (if g.fps > 30 then bpsPerPixel60X100 else bpsPerPixel30X100)

private def OrderedLoads : Nat → List Geometry → Prop
  | _, [] => True
  | prev, g :: gs => loadUnits g ≤ prev ∧ OrderedLoads (loadUnits g) gs

private theorem spatial_loads (fitSize : FitSize) (base : Geometry) (prev : Nat)
    (caps : List Size) : OrderedLoads (prev * 75) (spatialSteps fitSize base prev caps) := by
  induction caps generalizing prev with
  | nil => trivial
  | cons cap caps ih =>
    simp only [spatialSteps]
    split
    · next h =>
        have small := h.2
        simp only [minPixelReductionPct, Nat.reduceSub] at small
        simp only [OrderedLoads, loadUnits, Nat.not_lt_of_ge (Nat.min_le_right base.fps 30),
          ↓reduceIte, bpsPerPixel30X100]
        exact ⟨by omega, ih _⟩
    · exact ih _

private theorem base_loads (fitSize : FitSize) (base : Geometry) :
    OrderedLoads (loadUnits base) (buildRawTiers fitSize base).tail := by
  have spatial := spatial_loads fitSize base (base.width * base.height) lowerCaps
  simp only [buildRawTiers, List.tail_cons]
  split
  · next h =>
      simp only [OrderedLoads, loadUnits, h, Nat.lt_irrefl, ↓reduceIte, bpsPerPixel30X100,
        bpsPerPixel60X100]
      exact ⟨by omega, spatial⟩
  · next h =>
      simp only [loadUnits, h, ↓reduceIte, bpsPerPixel30X100]
      exact spatial

private theorem adjacent_thresholds (cap : Nat) (c : VideoCodec) (g : Geometry)
    (gs : List Geometry) (ordered : OrderedLoads (loadUnits g) gs) (i : Nat) :
    let ts := priceTiers cap c (g :: gs)
    downgradeAt ts (i + 1) ≤ upgradeAt ts i := by
  induction gs generalizing g i with
  | nil =>
    change 0 ≤ _
    exact Nat.zero_le _
  | cons x xs ih =>
    obtain ⟨h, rest⟩ := ordered
    cases i with
    | succ i => exact ih x rest i
    | zero =>
      have loads := Nat.mul_le_mul_right (codecBitrateScalePct c) h
      unfold loadUnits at loads
      change (makeTier cap c xs.isEmpty x).downgradeBelowBps ≤
        (makeTier cap c false g).upgradeAboveBps
      simp only [makeTier, Bool.false_eq_true, ↓reduceIte, upgradeMultiplierPct, downgradeCap,
        maxDowngradePct]
      split <;> omega

theorem thresholds_disjoint (l : QualityLadder) (bps : Nat) (high : aboveThreshold l bps) :
    ¬ belowThreshold l bps := by
  have ordered : downgradeAt l.tiers (l.current - 1 + 1) ≤ upgradeAt l.tiers (l.current - 1) :=
    adjacent_thresholds l.maxBitrate l.codec l.base _ (base_loads l.fitSize l.base) _
  rw [Nat.sub_add_cancel high.1] at ordered
  exact fun low => Nat.not_lt_of_ge (Nat.le_trans ordered high.2) low.2

private theorem evaluate_high (l : QualityLadder) (now bps : Nat) (active : bps ≠ 0)
    (high : aboveThreshold l bps) :
    evaluate l now bps false = trackUpgrade l now := by
  simp only [evaluate, Bool.false_eq_true, active, or_self, thresholds_disjoint l bps high,
    high, ↓reduceIte]

theorem upgrade_hold_exact (l : QualityLadder) (now bps : Nat) (active : bps ≠ 0)
    (valid : l.current < l.tiers.length) (room : 0 < l.current)
    (high : upgradeAt l.tiers (l.current - 1) ≤ bps)
    (fresh : now - l.aboveDipSince.getD now < 750) :
    let since := l.aboveSince.getD now
    let result := evaluate l now bps false
    (now - since < 10000 →
      result = ({ clearTimers l with aboveSince := some since }, none)) ∧
    (10000 ≤ now - since →
      result = ({ clearTimers l with current := l.current - 1 },
        some l.tiers[l.current - 1])) := by
  have idx : l.current - 1 < l.tiers.length := by omega
  simp only [evaluate_high l now bps active ⟨room, high⟩, trackUpgrade, recoverySince,
    upgradeDipGraceMs, Nat.not_le_of_lt fresh, ↓reduceIte, upgradeHoldMs, stepTo,
    List.getElem?_eq_getElem idx]
  constructor
  · intro early
    rw [ite_eq_right (Nat.not_le_of_lt early)]
  · intro late
    rw [ite_eq_left late]

-- This covers the first deadband sample (dip defaults to now) and every
-- subsequent sample up to and including the one that expires the timer.
theorem deadband_dip_grace_exact (l : QualityLadder) (now bps s : Nat)
    (active : bps ≠ 0) (noDown : ¬ belowThreshold l bps) (noUp : ¬ aboveThreshold l bps)
    (progress : l.aboveSince = some s) :
    let dip := l.aboveDipSince.getD now
    let result := evaluate l now bps false
    (now - dip < 750 →
      result = ({ l with belowSince := none, aboveDipSince := some dip }, none)) ∧
    (750 ≤ now - dip → result = (clearTimers l, none)) := by
  simp only [evaluate, Bool.false_eq_true, active, or_self, noDown, noUp, ↓reduceIte,
    trackDeadband, progress, Option.isSome_some, upgradeDipGraceMs]
  constructor
  · intro brief
    rw [ite_eq_right (Nat.not_le_of_lt brief)]
  · intro expired
    rw [ite_eq_left expired]

-- Recovery consumes the dip marker. A brief dip counts toward the hold,
-- so the recovery sample may itself finish the upgrade.
theorem brief_dip_recovery (l : QualityLadder) (now bps s dip : Nat)
    (active : bps ≠ 0) (valid : l.current < l.tiers.length) (high : aboveThreshold l bps)
    (progress : l.aboveSince = some s) (started : l.aboveDipSince = some dip)
    (brief : now - dip < 750) :
    let result := evaluate l now bps false
    (now - s < 10000 → result = ({ clearTimers l with aboveSince := some s }, none)) ∧
    (10000 ≤ now - s → result = stepTo l (l.current - 1)) := by
  have fresh : now - l.aboveDipSince.getD now < 750 := by rw [started]; exact brief
  have holds := upgrade_hold_exact l now bps active valid high.1 high.2 fresh
  have idx : l.current - 1 < l.tiers.length := by omega
  simp only [progress, Option.getD_some] at holds
  simp only [stepTo, List.getElem?_eq_getElem idx]
  exact holds

-- If no deadband sample arrived at expiry, recovery discards old progress
-- and immediately starts a new hold at now, matching get_or_insert(now).
theorem expired_dip_recovery (l : QualityLadder) (now bps dip : Nat)
    (active : bps ≠ 0) (high : aboveThreshold l bps)
    (started : l.aboveDipSince = some dip) (expired : 750 ≤ now - dip) :
    evaluate l now bps false = ({ clearTimers l with aboveSince := some now }, none) := by
  rw [evaluate_high l now bps active high]
  simp [trackUpgrade, recoverySince, started, upgradeDipGraceMs, expired, upgradeHoldMs]

end LoopcastProofs.VideoLadder
