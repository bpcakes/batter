import Std

namespace EnvelopeEncoding

abbrev Bytes := List UInt8
abbrev Buffer := Array UInt8

structure Header where
  keyId : Bytes
  descriptor : Bytes
  nonce : Bytes
  wrapped : Bytes
  idLength : 1 ≤ keyId.length ∧ keyId.length ≤ 128
  descriptorLength : descriptor.length = 14
  nonceLength : nonce.length = 12
  wrappedLength : wrapped.length = 48

def be16 (n : Nat) : Bytes :=
  [UInt8.ofNat (n / 256), UInt8.ofNat n]

def be32 (n : Nat) : Bytes :=
  be16 (n / 65536) ++ be16 n

def frame (xs : Bytes) : Bytes := be16 xs.length ++ xs

def atre : Bytes := [65, 84, 82, 69]
def atrs : Bytes := [65, 84, 82, 83]

/- Reference encodings form each inner value before measuring it. -/
def wrapper (h : Header) : Bytes :=
  [UInt8.ofNat h.keyId.length] ++ h.keyId ++ [UInt8.ofNat h.nonce.length] ++
    h.nonce ++ frame h.wrapped

def envelope (h : Header) : Bytes :=
  atre ++ frame h.descriptor ++ frame (wrapper h)

def reference (h : Header) (body : Bytes) : Bytes :=
  atrs ++ frame (envelope h) ++ be32 body.length ++ body

/- Calculate length prefixes without constructing the nested buffers. -/
def wrapperSize (h : Header) := 64 + h.keyId.length
def envelopeSize (h : Header) := 22 + wrapperSize h

theorem wrapper_size (h : Header) : (wrapper h).length = wrapperSize h := by
  simp [wrapper, wrapperSize, frame, be16, h.nonceLength, h.wrappedLength]
  omega

theorem envelope_size (h : Header) : (envelope h).length = envelopeSize h := by
  simp [envelope, envelopeSize, frame, atre, be16, h.descriptorLength, wrapper_size]
  omega

theorem bounded (h : Header) : wrapperSize h < 65536 ∧ envelopeSize h ≤ 256 := by
  have := h.idLength
  unfold envelopeSize wrapperSize
  omega

/-- Each writer appends to the supplied destination. -/
def writeWrapper (out : Buffer) (h : Header) : Buffer :=
  let out := out.push (UInt8.ofNat h.keyId.length) ++ h.keyId.toArray
  let out := out.push 12 ++ h.nonce.toArray
  out ++ (be16 48).toArray ++ h.wrapped.toArray

def writeEnvelope (out : Buffer) (h : Header) : Buffer :=
  let out := out ++ atre.toArray ++ (be16 14).toArray ++ h.descriptor.toArray
  writeWrapper (out ++ (be16 (wrapperSize h)).toArray) h

def fast (h : Header) (body : Bytes) : Buffer :=
  let out := Array.emptyWithCapacity (10 + envelopeSize h + body.length)
  let out := out ++ atrs.toArray ++ (be16 (envelopeSize h)).toArray
  writeEnvelope out h ++ (be32 body.length).toArray ++ body.toArray

theorem append_wrapper (out : Buffer) (h : Header) :
    (writeWrapper out h).toList = out.toList ++ wrapper h := by
  simp [writeWrapper, wrapper, frame, h.nonceLength, h.wrappedLength, List.append_assoc]

theorem append_envelope (out : Buffer) (h : Header) :
    (writeEnvelope out h).toList = out.toList ++ envelope h := by
  simp [writeEnvelope, append_wrapper, envelope, frame, h.descriptorLength,
    wrapper_size, List.append_assoc]

theorem equivalent (h : Header) (body : Bytes) :
    (fast h body).toList = reference h body := by
  simp [fast, append_envelope, reference, frame, envelope_size, List.append_assoc,
    Array.emptyWithCapacity]

theorem capacity (h : Header) (body : Bytes) :
    (fast h body).size = 10 + envelopeSize h + body.length := by
  have := congrArg List.length (equivalent h body)
  simp [reference, frame, atrs, be32, be16, envelope_size] at this
  omega

#print axioms equivalent
#print axioms bounded
#print axioms capacity
end EnvelopeEncoding
