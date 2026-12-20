import Init

/-! Rejoin timing and local voice transitions from core/src/room.rs. -/
namespace LoopcastProofs.RoomState

def rejoinDelaySecs (attempt : Nat) : Nat :=
  min (2 ^ min (attempt - 1) 5) 30

theorem rejoinDelaySecs_first_six :
    rejoinDelaySecs 1 = 1 ∧ rejoinDelaySecs 2 = 2 ∧ rejoinDelaySecs 3 = 4 ∧
    rejoinDelaySecs 4 = 8 ∧ rejoinDelaySecs 5 = 16 ∧ rejoinDelaySecs 6 = 30 := by
  decide

theorem rejoinDelaySecs_saturated (n : Nat) (h : 6 ≤ n) : rejoinDelaySecs n = 30 := by
  unfold rejoinDelaySecs
  rw [Nat.min_eq_right (show 5 ≤ n - 1 by omega)]
  decide

theorem rejoinDelaySecs_mono {a b : Nat} (h : a ≤ b) :
    rejoinDelaySecs a ≤ rejoinDelaySecs b := by
  have := Nat.pow_le_pow_right (show 2 > 0 by decide)
    (show min (a - 1) 5 ≤ min (b - 1) 5 by omega)
  unfold rejoinDelaySecs
  omega

theorem rejoinDelaySecs_bounds (n : Nat) :
    1 ≤ rejoinDelaySecs n ∧ rejoinDelaySecs n ≤ 30 :=
  ⟨rejoinDelaySecs_mono (Nat.zero_le n), Nat.min_le_right _ _⟩

inductive Cue where
  | Mute | Unmute | Deafen | Undeafen

structure LocalVoice where
  muted : Bool
  deafened : Bool

namespace LocalVoice

def micMuted (v : LocalVoice) : Bool := v.muted || v.deafened

def setMuted (v : LocalVoice) (m : Bool) : LocalVoice × Option Cue :=
  if m = v.micMuted then (v, none)
  else if m then ({ v with muted := true }, some .Mute)
  else ({ muted := false, deafened := false },
        some (if v.deafened then .Undeafen else .Unmute))

def setDeafened (v : LocalVoice) (d : Bool) : LocalVoice × Option Cue :=
  if d = v.deafened then (v, none)
  else ({ v with deafened := d }, some (if d then .Deafen else .Undeafen))

theorem micMuted_iff (v : LocalVoice) : v.micMuted = (v.muted || v.deafened) := rfl

theorem setMuted_noop_iff (v : LocalVoice) (m : Bool) :
    (v.setMuted m).2 = none ↔ m = v.micMuted := by
  unfold setMuted
  cases m <;> split <;> simp_all

theorem setMuted_noop (v : LocalVoice) (m : Bool) (h : (v.setMuted m).2 = none) :
    v.setMuted m = (v, none) := by
  exact ite_eq_left ((setMuted_noop_iff v m).mp h)

theorem mute_while_deafened_is_noop (v : LocalVoice) (h : v.deafened = true) :
    v.setMuted true = (v, none) := by
  simp [setMuted, micMuted, h]

theorem unmute_clears_both_and_cue (v : LocalVoice) (h : v.micMuted = true) :
    v.setMuted false = ({ muted := false, deafened := false },
      some (if v.deafened then Cue.Undeafen else Cue.Unmute)) := by
  simp [setMuted, h]

theorem setDeafened_preserves_manual_muted (v : LocalVoice) (d : Bool) :
    (v.setDeafened d).1.muted = v.muted ∧ (v.setDeafened d).1.deafened = d ∧
    ((v.setDeafened d).2 = none ↔ d = v.deafened) := by
  unfold setDeafened
  split <;> simp_all

end LocalVoice

/-- Values observed by the two relaxed loads in voice/mod.rs. Addition wraps. -/
def deviceOk (failedMarker progress : UInt64) : Bool :=
  failedMarker == 0 || (progress + 1) != failedMarker

theorem deviceOk_zero_marker (p : UInt64) : deviceOk 0 p = true := by
  simp [deviceOk]

theorem deviceOk_unhealthy_at_marked_progress (p : UInt64) (h : p + 1 ≠ 0) :
    deviceOk (p + 1) p = false := by
  simp [deviceOk, h]

theorem deviceOk_iff (m p : UInt64) : deviceOk m p = true ↔ m = 0 ∨ p + 1 ≠ m := by
  simp [deviceOk]

theorem deviceOk_recovers_on_next_progress (m p : UInt64) (_hm : m ≠ 0) (h : p + 1 = m) :
    deviceOk m (p + 1) = true := by
  rw [h, deviceOk_iff]
  right
  simp

/-- Includes the case where recording the failure itself wraps the marker to zero. -/
theorem deviceOk_recovers_including_wrap (p : UInt64) : deviceOk (p + 1) (p + 1) = true := by
  by_cases h : p + 1 = 0
  · rw [h, deviceOk_zero_marker]
  · exact deviceOk_recovers_on_next_progress _ p h rfl

end LoopcastProofs.RoomState
