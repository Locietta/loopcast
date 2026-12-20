import Init

/-! Integer rate control and capture pacing from encoder.rs and capture.rs. -/
namespace LoopcastProofs.RateControl

def u32Max : Nat := 4294967295

structure RateControlTargets where
  meanBps : Nat
  peakBps : Nat
  hrdBufferBytes : Nat

def rateControlTargets (meanBps : Nat) : RateControlTargets :=
  let mean := max meanBps 1
  ⟨mean, min u32Max (mean + mean / 4), max 1 (mean * 3 / 80)⟩

theorem mean_positive (n : Nat) : 1 ≤ (rateControlTargets n).meanBps :=
  Nat.le_max_right _ _

theorem peak_exact (n : Nat) :
    let r := rateControlTargets n
    r.peakBps = min u32Max (r.meanBps + r.meanBps / 4) := rfl

theorem peak_at_least_mean (n : Nat) (h : n ≤ u32Max) :
    (rateControlTargets n).meanBps ≤ (rateControlTargets n).peakBps := by
  unfold rateControlTargets u32Max at *
  dsimp
  omega

theorem peak_bounded (n : Nat) : (rateControlTargets n).peakBps ≤ u32Max :=
  Nat.min_le_left _ _

theorem hrd_positive (n : Nat) : 1 ≤ (rateControlTargets n).hrdBufferBytes :=
  Nat.le_max_left _ _

theorem hrd_fits_u32 (n : Nat) (h : n ≤ u32Max) :
    (rateControlTargets n).hrdBufferBytes ≤ u32Max := by
  simp only [rateControlTargets, u32Max] at *
  omega

inductive VideoCodec where
  | H264 | Hevc | Av1

def codecBitrateScalePct : VideoCodec → Nat
  | .H264 => 100
  | .Hevc => 78
  | .Av1 => 65

-- At zero both arguments of max vanish, including the budget-limited floor.
def scaleBitrateForCodec (bps : Nat) (codec : VideoCodec) : Nat :=
  max ((bps * codecBitrateScalePct codec + 50) / 100) (min 250000 bps)

theorem scale_zero (c : VideoCodec) : scaleBitrateForCodec 0 c = 0 := by
  simp [scaleBitrateForCodec]

theorem scale_le_budget (bps : Nat) (c : VideoCodec) :
    scaleBitrateForCodec bps c ≤ bps := by
  cases c <;> simp only [scaleBitrateForCodec, codecBitrateScalePct] <;> omega

theorem scale_floor (bps : Nat) (c : VideoCodec) (h : 250000 ≤ bps) :
    250000 ≤ scaleBitrateForCodec bps c := by
  unfold scaleBitrateForCodec
  omega

theorem scale_small_budget (bps : Nat) (c : VideoCodec) (h : bps ≤ 250000) :
    scaleBitrateForCodec bps c = bps := by
  have upper := scale_le_budget bps c
  unfold scaleBitrateForCodec at *
  omega

theorem scale_monotone (c : VideoCodec) {a b : Nat} (h : a ≤ b) :
    scaleBitrateForCodec a c ≤ scaleBitrateForCodec b c := by
  have := Nat.mul_le_mul_right (codecBitrateScalePct c) h
  unfold scaleBitrateForCodec
  omega

theorem scale_codec_order (bps : Nat) :
    scaleBitrateForCodec bps .Av1 ≤ scaleBitrateForCodec bps .Hevc ∧
    scaleBitrateForCodec bps .Hevc ≤ scaleBitrateForCodec bps .H264 := by
  simp only [scaleBitrateForCodec, codecBitrateScalePct]
  omega

def wgcMinInterval100ns (targetFps : Nat) : Nat :=
  let fps := max 1 (min targetFps 240)
  8500000 / fps

private theorem strict_div_gap {a b fps : Nat} (pos : 0 < fps) (gap : a + fps ≤ b) :
    a / fps < b / fps := by
  apply (Nat.le_div_iff_mul_le pos).mpr
  rw [Nat.succ_mul]
  exact Nat.le_trans (Nat.add_le_add_right (Nat.div_mul_le_self a fps) fps) gap

theorem wgc_interval_bounds (fps : Nat) (lo : 1 ≤ fps) (hi : fps ≤ 240) :
    5000000 / fps < wgcMinInterval100ns fps ∧
    wgcMinInterval100ns fps < 10000000 / fps := by
  rw [wgcMinInterval100ns, Nat.min_eq_left hi, Nat.max_eq_right lo]
  exact ⟨strict_div_gap lo (by omega), strict_div_gap lo (by omega)⟩

end LoopcastProofs.RateControl
