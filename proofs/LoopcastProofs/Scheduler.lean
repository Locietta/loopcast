import Init

/-!
Video scheduling in proto/src/scheduler.rs. Times are whole milliseconds except
for the wait estimate. Byte counts and rates use unbounded natural arithmetic.
-/
namespace LoopcastProofs.Scheduler

/-- Serialized header plus symbol payload in video_dgram.rs. -/
def maxVideoDatagram : Nat := 48 + 1112
def minCap : Nat := 8 * maxVideoDatagram
def maxCap : Nat := 96 * maxVideoDatagram

private def clamp (x lo hi : Nat) : Nat := min (max x lo) hi

private theorem clamp_mono {x y lo hi : Nat} (h : x ≤ y) : clamp x lo hi ≤ clamp y lo hi := by
  unfold clamp
  omega

def videoQuinnBufferCap (cwnd : Nat) (pacingBps : Option Nat) : Nat :=
  let cwndCap := max (cwnd * 3 / 4) minCap
  let timeCap := match pacingBps with
    | some p => if p > 0 then (p / 8) * 10 / 1000 else cwndCap
    | none => cwndCap
  clamp (min cwndCap (max timeCap minCap)) minCap maxCap

theorem videoQuinnBufferCap_bounds (cwnd : Nat) (pacingBps : Option Nat) :
    minCap ≤ videoQuinnBufferCap cwnd pacingBps ∧ videoQuinnBufferCap cwnd pacingBps ≤ maxCap := by
  have : minCap ≤ maxCap := by decide
  simp only [videoQuinnBufferCap, clamp]
  omega

theorem videoQuinnBufferCap_le_cwndCap (cwnd : Nat) (pacingBps : Option Nat) :
    videoQuinnBufferCap cwnd pacingBps ≤ max (cwnd * 3 / 4) minCap := by
  simp only [videoQuinnBufferCap, clamp]
  omega

theorem videoQuinnBufferCap_le_timeCap (cwnd p : Nat) (hp : 0 < p) :
    videoQuinnBufferCap cwnd (some p) ≤ max ((p / 8) * 10 / 1000) minCap := by
  simp only [videoQuinnBufferCap, hp, ↓reduceIte, clamp]
  omega

theorem videoQuinnBufferCap_mono_cwnd {cwnd1 cwnd2 : Nat} (p : Option Nat) (h : cwnd1 ≤ cwnd2) :
    videoQuinnBufferCap cwnd1 p ≤ videoQuinnBufferCap cwnd2 p := by
  cases p with
  | none => simp only [videoQuinnBufferCap, clamp]; omega
  | some bps =>
    by_cases hb : bps > 0 <;> simp only [videoQuinnBufferCap, hb, ↓reduceIte, clamp] <;> omega

theorem videoQuinnBufferCap_mono_pacing (cwnd : Nat) {p1 p2 : Nat} (hp : 0 < p1) (h : p1 ≤ p2) :
    videoQuinnBufferCap cwnd (some p1) ≤ videoQuinnBufferCap cwnd (some p2) := by
  have hp2 := Nat.lt_of_lt_of_le hp h
  simp only [videoQuinnBufferCap, hp, hp2, ↓reduceIte, clamp]
  omega

def minWaitUs : Nat := 1000
def maxWaitUs : Nat := 6000

def divCeil (a b : Nat) : Nat := (a + b - 1) / b

private theorem divCeil_antitone (a : Nat) {b c : Nat} (hb : 0 < b) (h : b ≤ c) :
    divCeil a c ≤ divCeil a b := by
  unfold divCeil
  have := (Nat.div_le_iff_le_mul hb).mp (Nat.le_refl ((a + b - 1) / b))
  apply (Nat.div_le_iff_le_mul (Nat.lt_of_lt_of_le hb h)).mpr
  have := Nat.mul_le_mul_left ((a + b - 1) / b) h
  omega

def estimateSpaceWaitUs (availBytes capBytes pendingBytes : Nat) (pacingBps : Option Nat) : Nat :=
  match pacingBps with
  | none | some 0 => 2000
  | some (bps + 1) =>
    let targetBytes := clamp (min (capBytes / 3) pendingBytes) maxVideoDatagram
      (max capBytes maxVideoDatagram)
    let deficit := max (targetBytes - availBytes) maxVideoDatagram
    clamp (divCeil (deficit * 8000000) (bps + 1)) minWaitUs maxWaitUs

theorem estimateSpaceWaitUs_bounds (a c p : Nat) (bps : Option Nat) :
    1000 ≤ estimateSpaceWaitUs a c p bps ∧ estimateSpaceWaitUs a c p bps ≤ 6000 := by
  unfold estimateSpaceWaitUs
  split
  · decide
  · decide
  · simp only [clamp, minWaitUs, maxWaitUs]
    omega

theorem estimateSpaceWaitUs_none_or_zero (a c p : Nat) :
    estimateSpaceWaitUs a c p none = 2000 ∧ estimateSpaceWaitUs a c p (some 0) = 2000 :=
  ⟨rfl, rfl⟩

theorem estimateSpaceWaitUs_antitone_pacing (a c p : Nat) {p1 p2 : Nat}
    (hp : 0 < p1) (h : p1 ≤ p2) :
    estimateSpaceWaitUs a c p (some p2) ≤ estimateSpaceWaitUs a c p (some p1) := by
  cases p1 with
  | zero => omega
  | succ b =>
    cases p2 with
    | zero => omega
    | succ d =>
      simp only [estimateSpaceWaitUs]
      apply clamp_mono
      exact divCeil_antitone _ hp h

structure ScheduledDatagram where
  keyframe : Bool
  enqueuedMs : Nat
  deadlineMs : Nat
  byteLen : Nat

structure VideoSendScheduler where
  maxQueuedBytes : Nat
  queuedBytes : Nat := 0
  repairs : List ScheduledDatagram := []
  keyframes : List ScheduledDatagram := []
  deltas : List ScheduledDatagram := []
  lastKeyframeEnqueued : Option Nat := none
  droppedExpired : Nat := 0
  droppedOverflow : Nat := 0

namespace VideoSendScheduler

def sumBytes : List ScheduledDatagram → Nat
  | [] => 0
  | pkt :: rest => pkt.byteLen + sumBytes rest

private theorem sumBytes_push (q : List ScheduledDatagram) (pkt : ScheduledDatagram) :
    sumBytes (q ++ [pkt]) = sumBytes q + pkt.byteLen := by
  induction q with
  | nil => simp [sumBytes]
  | cons _ _ ih => simp [sumBytes, ih, Nat.add_assoc]

def BytesConserved (s : VideoSendScheduler) : Prop :=
  s.queuedBytes = sumBytes s.repairs + sumBytes s.keyframes + sumBytes s.deltas

def new (maxQueuedBytes : Nat) : VideoSendScheduler :=
  { maxQueuedBytes := max maxQueuedBytes (3 * 1024 * 1024) }

def clear (s : VideoSendScheduler) : VideoSendScheduler :=
  { s with repairs := [], keyframes := [], deltas := [], lastKeyframeEnqueued := none,
           queuedBytes := 0 }

theorem new_bytesConserved (cap : Nat) : (new cap).BytesConserved := rfl

theorem clear_bytesConserved (s : VideoSendScheduler) : s.clear.BytesConserved := rfl

/-- The running byte count covers all queues. Only the selected FIFO is modified. -/
structure QueueResult where
  queue : List ScheduledDatagram
  bytes : Nat
  dropped : Nat

private def dropFront (drop : Nat → ScheduledDatagram → Bool)
    (q : List ScheduledDatagram) (bytes dropped : Nat) : QueueResult :=
  match q with
  | [] => ⟨[], bytes, dropped⟩
  | pkt :: rest =>
    if drop bytes pkt then dropFront drop rest (bytes - pkt.byteLen) (dropped + 1)
    else ⟨q, bytes, dropped⟩

private theorem dropFront_accounting (drop : Nat → ScheduledDatagram → Bool)
    (q : List ScheduledDatagram) (bytes dropped other : Nat) (h : bytes = other + sumBytes q) :
    let r := dropFront drop q bytes dropped
    r.bytes = other + sumBytes r.queue := by
  induction q generalizing bytes dropped with
  | nil => exact h
  | cons pkt rest ih =>
    simp only [dropFront]
    split
    · apply ih
      simp only [sumBytes] at h
      omega
    · exact h

def pruneQueue (nowMs : Nat) (q : List ScheduledDatagram) (bytes dropped : Nat) : QueueResult :=
  dropFront (fun _ pkt => decide (nowMs ≥ pkt.deadlineMs)) q bytes dropped

def pruneExpired (s : VideoSendScheduler) (nowMs : Nat) : VideoSendScheduler :=
  let r := pruneQueue nowMs s.repairs s.queuedBytes s.droppedExpired
  let k := pruneQueue nowMs s.keyframes r.bytes r.dropped
  let d := pruneQueue nowMs s.deltas k.bytes k.dropped
  { s with repairs := r.queue, keyframes := k.queue, deltas := d.queue,
           queuedBytes := d.bytes, droppedExpired := d.dropped }

theorem pruneExpired_bytesConserved (s : VideoSendScheduler) (nowMs : Nat)
    (h : s.BytesConserved) : (s.pruneExpired nowMs).BytesConserved := by
  unfold BytesConserved at h
  let r := pruneQueue nowMs s.repairs s.queuedBytes s.droppedExpired
  let k := pruneQueue nowMs s.keyframes r.bytes r.dropped
  have hr : r.bytes = sumBytes s.keyframes + sumBytes s.deltas + sumBytes r.queue :=
    dropFront_accounting _ _ _ _ _ (by omega)
  have hk : k.bytes = sumBytes r.queue + sumBytes s.deltas + sumBytes k.queue :=
    dropFront_accounting _ _ _ _ _ (by omega)
  exact dropFront_accounting _ s.deltas k.bytes k.dropped
    (sumBytes r.queue + sumBytes k.queue) (by omega)

def pushRepair (s : VideoSendScheduler) (pkt : ScheduledDatagram) (nowMs : Nat) :
    VideoSendScheduler × Bool :=
  if nowMs ≥ pkt.deadlineMs ∨ s.repairs.length ≥ 128 then (s, false)
  else ({ s with queuedBytes := s.queuedBytes + pkt.byteLen, repairs := s.repairs ++ [pkt] }, true)

theorem pushRepair_bytesConserved (s : VideoSendScheduler) (pkt : ScheduledDatagram) (nowMs : Nat)
    (h : s.BytesConserved) : (s.pushRepair pkt nowMs).1.BytesConserved := by
  unfold pushRepair
  split
  · exact h
  · simp only [BytesConserved, sumBytes_push] at *
    omega

private def makeRoom (s : VideoSendScheduler) (pkt : ScheduledDatagram) : VideoSendScheduler :=
  let last := match s.lastKeyframeEnqueued with
    | none => pkt.enqueuedMs
    | some prev => max prev pkt.enqueuedMs
  let d := dropFront (fun bytes _ => decide (bytes + pkt.byteLen > s.maxQueuedBytes))
    s.deltas s.queuedBytes s.droppedOverflow
  { s with lastKeyframeEnqueued := some last, deltas := d.queue, queuedBytes := d.bytes,
           droppedOverflow := d.dropped }

private theorem makeRoom_bytesConserved (s : VideoSendScheduler) (pkt : ScheduledDatagram)
    (h : s.BytesConserved) : (s.makeRoom pkt).BytesConserved :=
  dropFront_accounting _ s.deltas s.queuedBytes s.droppedOverflow
    (sumBytes s.repairs + sumBytes s.keyframes) h

def pushVideo (s : VideoSendScheduler) (pkt : ScheduledDatagram) (nowMs : Nat) :
    VideoSendScheduler × Bool :=
  let t := s.pruneExpired nowMs
  if nowMs ≥ pkt.deadlineMs then ({ t with droppedExpired := t.droppedExpired + 1 }, false)
  else if pkt.keyframe then
    let u := t.makeRoom pkt
    ({ u with queuedBytes := u.queuedBytes + pkt.byteLen, keyframes := u.keyframes ++ [pkt] }, true)
  else if t.queuedBytes + pkt.byteLen > t.maxQueuedBytes then
    ({ t with droppedOverflow := t.droppedOverflow + 1 }, false)
  else
    ({ t with queuedBytes := t.queuedBytes + pkt.byteLen, deltas := t.deltas ++ [pkt] }, true)

theorem pushVideo_bytesConserved (s : VideoSendScheduler) (pkt : ScheduledDatagram) (nowMs : Nat)
    (h : s.BytesConserved) : (s.pushVideo pkt nowMs).1.BytesConserved := by
  have ht := s.pruneExpired_bytesConserved nowMs h
  simp only [pushVideo]
  split
  · exact ht
  split
  · have hu := makeRoom_bytesConserved _ pkt ht
    simp only [BytesConserved, sumBytes_push] at hu ⊢
    omega
  split
  · exact ht
  · simp only [BytesConserved, sumBytes_push] at ht ⊢
    omega

def pushVideoFrame (s : VideoSendScheduler) (pkts : List ScheduledDatagram)
    (keyframe : Bool) (nowMs : Nat) : VideoSendScheduler × Bool :=
  let t := s.pruneExpired nowMs
  match pkts with
  | [] => (t, false)
  | first :: _ =>
    if nowMs ≥ first.deadlineMs then
      ({ t with droppedExpired := t.droppedExpired + pkts.length }, false)
    else if !keyframe && t.queuedBytes + sumBytes pkts > t.maxQueuedBytes then
      ({ t with droppedOverflow := t.droppedOverflow + pkts.length }, false)
    else (pkts.foldl (fun u pkt => (u.pushVideo pkt nowMs).1) t, true)

private theorem pushAll_bytesConserved (s : VideoSendScheduler) (pkts : List ScheduledDatagram)
    (nowMs : Nat) (h : s.BytesConserved) :
    (pkts.foldl (fun u pkt => (u.pushVideo pkt nowMs).1) s).BytesConserved := by
  induction pkts generalizing s with
  | nil => exact h
  | cons pkt _ ih => exact ih _ (s.pushVideo_bytesConserved pkt nowMs h)

theorem pushVideoFrame_bytesConserved (s : VideoSendScheduler) (pkts : List ScheduledDatagram)
    (keyframe : Bool) (nowMs : Nat) (h : s.BytesConserved) :
    (s.pushVideoFrame pkts keyframe nowMs).1.BytesConserved := by
  have ht := s.pruneExpired_bytesConserved nowMs h
  cases pkts with
  | nil => exact ht
  | cons first rest =>
    simp only [pushVideoFrame]
    split
    · exact ht
    split
    · exact ht
    · exact pushAll_bytesConserved _ (first :: rest) nowMs ht

/-- Equality of the full state pins down every queue, byte count and other counter. -/
theorem pushVideoFrame_delta_overflow_atomic (s : VideoSendScheduler)
    (pkts : List ScheduledDatagram) (keyframe : Bool) (nowMs : Nat)
    (hd : keyframe = false) (hne : pkts ≠ []) (hlive : nowMs < (pkts.head hne).deadlineMs)
    (hover : (s.pruneExpired nowMs).queuedBytes + sumBytes pkts >
      (s.pruneExpired nowMs).maxQueuedBytes) :
    let t := s.pruneExpired nowMs
    s.pushVideoFrame pkts keyframe nowMs =
      ({ t with droppedOverflow := t.droppedOverflow + pkts.length }, false) := by
  cases pkts with
  | nil => contradiction
  | cons first rest =>
    change nowMs < first.deadlineMs at hlive
    simp [pushVideoFrame, hd, Nat.not_le_of_lt hlive, hover]

private def popNextUnpruned (s : VideoSendScheduler) :
    VideoSendScheduler × Option ScheduledDatagram :=
  match s.repairs, s.keyframes, s.deltas with
  | pkt :: rest, _, _ =>
    ({ s with repairs := rest, queuedBytes := s.queuedBytes - pkt.byteLen }, some pkt)
  | [], pkt :: rest, _ =>
    ({ s with keyframes := rest, queuedBytes := s.queuedBytes - pkt.byteLen }, some pkt)
  | [], [], pkt :: rest =>
    ({ s with deltas := rest, queuedBytes := s.queuedBytes - pkt.byteLen }, some pkt)
  | [], [], [] => (s, none)

def popNext (s : VideoSendScheduler) (nowMs : Nat) : VideoSendScheduler × Option ScheduledDatagram :=
  (s.pruneExpired nowMs).popNextUnpruned

private theorem popNextUnpruned_bytesConserved (s : VideoSendScheduler) (h : s.BytesConserved) :
    s.popNextUnpruned.1.BytesConserved := by
  unfold BytesConserved at h
  unfold popNextUnpruned
  split <;> simp_all only [BytesConserved, sumBytes] <;> omega

theorem popNext_bytesConserved (s : VideoSendScheduler) (nowMs : Nat) (h : s.BytesConserved) :
    (s.popNext nowMs).1.BytesConserved :=
  popNextUnpruned_bytesConserved _ (s.pruneExpired_bytesConserved nowMs h)

private theorem pruneQueue_live (nowMs : Nat) (q : List ScheduledDatagram) (bytes dropped : Nat)
    (pkt : ScheduledDatagram) (h : (pruneQueue nowMs q bytes dropped).queue.head? = some pkt) :
    nowMs < pkt.deadlineMs := by
  induction q generalizing bytes dropped with
  | nil => simp [pruneQueue, dropFront] at h
  | cons first rest ih =>
    simp only [pruneQueue, dropFront, decide_eq_true_eq] at h
    split at h
    · exact ih _ _ h
    · simp only [List.head?_cons, Option.some.injEq] at h
      subst pkt
      omega

/-- Concatenating in priority order specifies both selection and FIFO removal. -/
def priorityOrder (s : VideoSendScheduler) : List ScheduledDatagram :=
  s.repairs ++ s.keyframes ++ s.deltas

private theorem popNextUnpruned_fifo (s : VideoSendScheduler) :
    s.popNextUnpruned.2 = s.priorityOrder.head? ∧
    s.popNextUnpruned.1.priorityOrder = s.priorityOrder.tail := by
  unfold popNextUnpruned
  split <;> simp_all [priorityOrder]

private theorem popNextUnpruned_live (s : VideoSendScheduler) (nowMs : Nat)
    (hr : ∀ pkt, s.repairs.head? = some pkt → nowMs < pkt.deadlineMs)
    (hk : ∀ pkt, s.keyframes.head? = some pkt → nowMs < pkt.deadlineMs)
    (hd : ∀ pkt, s.deltas.head? = some pkt → nowMs < pkt.deadlineMs)
    (pkt : ScheduledDatagram) (hp : s.popNextUnpruned.2 = some pkt) :
    nowMs < pkt.deadlineMs := by
  unfold popNextUnpruned at hp
  split at hp
  · apply hr
    simp_all
  · apply hk
    simp_all
  · apply hd
    simp_all
  · contradiction

theorem popNext_priority (s : VideoSendScheduler) (nowMs : Nat) :
    let t := s.pruneExpired nowMs
    let result := s.popNext nowMs
    result.2 = t.priorityOrder.head? ∧ result.1.priorityOrder = t.priorityOrder.tail ∧
      ∀ pkt, result.2 = some pkt → nowMs < pkt.deadlineMs := by
  have hf := popNextUnpruned_fifo (s.pruneExpired nowMs)
  exact ⟨hf.1, hf.2, popNextUnpruned_live (s.pruneExpired nowMs) nowMs
    (pruneQueue_live _ _ _ _) (pruneQueue_live _ _ _ _) (pruneQueue_live _ _ _ _)⟩

def idrBurstGrace (s : VideoSendScheduler) (nowMs : Nat) : Nat :=
  match s.lastKeyframeEnqueued with
  | none => 0
  | some kf =>
    let sinceMs := nowMs - kf
    if sinceMs ≤ 120 then 120
    else if sinceMs < 240 then 120 * (240 - sinceMs) / (240 - 120)
    else 0

private def frontAge (q : List ScheduledDatagram) (nowMs grace : Nat) : Nat :=
  match q.head? with
  | some pkt => if nowMs < pkt.deadlineMs then nowMs - pkt.enqueuedMs - grace else 0
  | none => 0

def keyframeExcess (s : VideoSendScheduler) (nowMs : Nat) : Nat :=
  frontAge s.keyframes nowMs 120

def queueAge (s : VideoSendScheduler) (nowMs : Nat) : Nat :=
  let deltaAge := frontAge s.deltas nowMs (s.idrBurstGrace nowMs)
  max deltaAge (s.keyframeExcess nowMs)

theorem idrBurstGrace_bounds_and_phases (s : VideoSendScheduler) (nowMs : Nat) :
    (0 ≤ s.idrBurstGrace nowMs ∧ s.idrBurstGrace nowMs ≤ 120) ∧
    (s.lastKeyframeEnqueued = none → s.idrBurstGrace nowMs = 0) ∧
    ∀ kf, s.lastKeyframeEnqueued = some kf →
      (nowMs - kf ≤ 120 → s.idrBurstGrace nowMs = 120) ∧
      (120 < nowMs - kf → nowMs - kf < 240 → s.idrBurstGrace nowMs = 240 - (nowMs - kf)) ∧
      (240 ≤ nowMs - kf → s.idrBurstGrace nowMs = 0) ∧
      ∀ delta, s.deltas.head? = some delta → nowMs < delta.deadlineMs →
        (nowMs - kf ≤ 120 → nowMs - delta.enqueuedMs ≤ 120 →
          s.queueAge nowMs = s.keyframeExcess nowMs) ∧
        (240 ≤ nowMs - kf → s.keyframeExcess nowMs ≤ nowMs - delta.enqueuedMs →
          s.queueAge nowMs = nowMs - delta.enqueuedMs) := by
  constructor
  · simp only [idrBurstGrace]
    split
    · decide
    · split <;> first | decide | split <;> omega
  refine ⟨fun h => by simp [idrBurstGrace, h], ?_⟩
  intro kf hk
  have full (h : nowMs - kf ≤ 120) : s.idrBurstGrace nowMs = 120 := by
    simp [idrBurstGrace, hk, h]
  have late (h : 240 ≤ nowMs - kf) : s.idrBurstGrace nowMs = 0 := by
    simp [idrBurstGrace, hk, show ¬nowMs - kf ≤ 120 by omega, Nat.not_lt_of_le h]
  refine ⟨full, ?_, late, ?_⟩
  · intro hlo hhi
    simp [idrBurstGrace, hk, Nat.not_le_of_lt hlo, hhi]
  · intro delta hd hlive
    constructor
    · intro h ha
      simp [queueAge, frontAge, hd, hlive, full h, Nat.sub_eq_zero_of_le ha]
    · intro h he
      simp [queueAge, frontAge, hd, hlive, late h, Nat.max_eq_left he]

end VideoSendScheduler
end LoopcastProofs.Scheduler
