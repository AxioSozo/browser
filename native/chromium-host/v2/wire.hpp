#pragma once
// engine-surface-v2 wire codec, host side (contracts/engine-surface-v2.md §5).
//
// Mirrors crates/native-surface/src/wire.rs byte for byte: the host encodes the host -> shell
// kinds and decodes the shell -> host kinds. Decoding is strict and canonical like the
// reference: exact body length, reserved and padding bytes zero, enums in range, booleans
// 0/1, unused slots zero, valid UTF-16. A message that fails decoding fails the channel
// (the shell is the host's parent and an honest shell never sends one).
#include <cstddef>
#include <cstdint>
#include <cstring>
#include <string>
#include <vector>

namespace axio::v2 {

constexpr uint32_t Magic = 0x32535841;  // "AXS2" little-endian
constexpr uint16_t VersionMajor = 2, VersionMinor = 0;
constexpr size_t HeaderLen = 16, MaxMessage = 4096, TokenLen = 32;
constexpr uint32_t MaxDimension = 8192;
constexpr int32_t MaxCoord256 = 16384 * 256, MaxWheel256 = 4096 * 256;

enum Kind : uint16_t {
  Connect = 0x0001, Heartbeat = 0x0002, BufferAdd = 0x0010, BufferRemove = 0x0011, Frame = 0x0012,
  SurfaceHide = 0x0013, Cursor = 0x0020, TextInput = 0x0021, InputAck = 0x0022,
  Connected = 0x8001, Release = 0x8010, BeginFrame = 0x8011, TargetConfig = 0x8012, Pointer = 0x8020,
  Wheel = 0x8021, Key = 0x8022, Gesture = 0x8023, ImeSetComposition = 0x8030, ImeCommit = 0x8031,
  ImeFinish = 0x8032, ImeCancel = 0x8033, Drag = 0x8040,
};

constexpr uint64_t CapExternalBeginFrame = 1, CapPopupSurfaces = 2, CapCustomCursor = 4, CapIme = 8, CapDrag = 16,
                   CapAcquireFences = 32, CapReleaseFences = 64, CapsMask = 0x7f;
constexpr uint32_t FourccArgb = 0x34325241;  // "AR24"
enum Role : uint8_t { RoleContent = 1, RolePopup = 2, RoleCursor = 3 };
enum Storage : uint8_t { StorageIoSurface = 1, StorageDmaBuf = 2, StorageShm = 3 };
enum PointerKind : uint8_t { PMove = 1, PDown = 2, PUp = 3, PEnter = 4, PLeave = 5, PCancel = 6 };
enum Button : uint8_t { BNone = 0, BLeft = 1, BMiddle = 2, BRight = 3, BBack = 4, BForward = 5 };
enum KeyKind : uint8_t { KDown = 1, KUp = 2, KRepeat = 3 };
enum TextMode : uint8_t { TmNone = 0, TmText = 1, TmPassword = 2, TmNumber = 3, TmEmail = 4, TmUrl = 5, TmTel = 6, TmSearch = 7 };
enum Verdict : uint8_t { NotConsumed = 0, Consumed = 1, Dropped = 2 };
constexpr uint8_t ConfigVisible = 1, ConfigFocused = 2, ConfigOccluded = 4;
constexpr uint32_t BeginFrameRepaint = 1;

struct Rect { int32_t x = 0, y = 0, width = 0, height = 0; };

// ---- Encoder (host -> shell) ---------------------------------------------------------------
class Writer {
 public:
  explicit Writer(uint16_t kind) { u32(Magic); u16(kind); u16(0); u64(0); }
  void u8(uint8_t v) { buf_.push_back(v); }
  void u16(uint16_t v) { for (int i = 0; i < 2; ++i) buf_.push_back(uint8_t(v >> (8 * i))); }
  void u32(uint32_t v) { for (int i = 0; i < 4; ++i) buf_.push_back(uint8_t(v >> (8 * i))); }
  void i32(int32_t v) { u32(uint32_t(v)); }
  void u64(uint64_t v) { for (int i = 0; i < 8; ++i) buf_.push_back(uint8_t(v >> (8 * i))); }
  void zero(size_t n) { buf_.insert(buf_.end(), n, 0); }
  void bytes(const uint8_t* p, size_t n) { buf_.insert(buf_.end(), p, p + n); }
  void rect(const Rect& r) { i32(r.x); i32(r.y); i32(r.width); i32(r.height); }
  // Finishes the message with its sequence number (assigned only when it goes out).
  std::vector<uint8_t> finish(uint64_t seq) const {
    std::vector<uint8_t> out = buf_;
    uint16_t body = uint16_t(out.size() - HeaderLen);
    out[6] = uint8_t(body); out[7] = uint8_t(body >> 8);
    for (int i = 0; i < 8; ++i) out[8 + i] = uint8_t(seq >> (8 * i));
    return out;
  }
  size_t size() const { return buf_.size(); }
 private:
  std::vector<uint8_t> buf_;
};

inline Writer connectMsg(const uint8_t token[TokenLen], uint32_t pid, uint64_t caps) {
  Writer w(Connect); w.bytes(token, TokenLen); w.u32(pid); w.u16(VersionMajor); w.u16(VersionMinor); w.u64(caps); return w;
}
inline Writer heartbeatMsg(uint64_t sequence, uint64_t now) { Writer w(Heartbeat); w.u64(sequence); w.u64(now); return w; }
struct Plane { uint32_t offset = 0, stride = 0; };
inline Writer bufferAddMsg(uint64_t target, uint64_t totalBytes, uint64_t modifier, uint32_t id, uint32_t width,
                           uint32_t height, uint8_t role, uint8_t storage, uint8_t planeCount, const Plane* planes) {
  Writer w(BufferAdd);
  w.u64(target); w.u64(totalBytes); w.u64(modifier); w.u32(id); w.u32(width); w.u32(height); w.u32(FourccArgb);
  w.u8(role); w.u8(storage); w.u8(planeCount); w.u8(0); w.u16(1 /* sRGB */); w.u16(1 /* premultiplied */);
  for (int i = 0; i < 4; ++i) { w.u32(i < planeCount ? planes[i].offset : 0); w.u32(i < planeCount ? planes[i].stride : 0); }
  return w;
}
inline Writer bufferRemoveMsg(uint64_t target, uint32_t id) { Writer w(BufferRemove); w.u64(target); w.u32(id); w.u32(0); return w; }
struct FrameFields {
  uint64_t target = 0, frameId = 0, documentGeneration = 0, navigationGeneration = 0, beginFrameSeq = 0, inputSeq = 0;
  uint64_t paintNs = 0, sendNs = 0;
  uint32_t identity = 0, bufferId = 0, configSeq = 0;
  uint8_t role = RoleContent, flags = 0;
  uint32_t contentWidth = 0, contentHeight = 0, logicalWidth = 0, logicalHeight = 0, scale120 = 120;
  int32_t popupX = 0, popupY = 0;
  std::vector<Rect> damage;  // empty = full damage
};
inline Writer frameMsg(const FrameFields& f) {
  Writer w(Frame);
  w.u64(f.target); w.u64(f.frameId); w.u64(f.documentGeneration); w.u64(f.navigationGeneration); w.u64(f.beginFrameSeq);
  w.u64(f.inputSeq); w.u64(f.paintNs); w.u64(f.sendNs); w.u32(f.identity); w.u32(f.bufferId); w.u32(f.configSeq);
  w.u8(f.role); w.u8(f.flags); w.u16(uint16_t(f.damage.size())); w.u32(f.contentWidth); w.u32(f.contentHeight);
  w.u32(f.logicalWidth); w.u32(f.logicalHeight); w.u32(f.scale120); w.u32(0); w.i32(f.popupX); w.i32(f.popupY);
  for (const Rect& r : f.damage) w.rect(r);
  return w;
}
inline Writer surfaceHideMsg(uint64_t target) { Writer w(SurfaceHide); w.u64(target); w.u8(RolePopup); w.zero(7); return w; }
inline Writer cursorMsg(uint64_t target, uint64_t gen, uint16_t keyword) {
  Writer w(Cursor); w.u64(target); w.u64(gen); w.u32(0); w.u16(keyword); w.u16(0); w.u16(0); w.u16(0); w.u16(0); w.u16(0);
  w.u32(120); w.u32(0); return w;
}
inline Writer textInputMsg(uint64_t target, uint64_t gen, uint64_t inputSeq, Rect caret, uint8_t mode, bool composing) {
  Writer w(TextInput); w.u64(target); w.u64(gen); w.u64(inputSeq); w.rect(caret); w.u8(mode); w.u8(composing ? 1 : 0); w.zero(6);
  return w;
}
inline Writer inputAckMsg(uint64_t target, uint64_t inputSeq, uint8_t verdict) {
  Writer w(InputAck); w.u64(target); w.u64(inputSeq); w.u8(verdict); w.zero(7); return w;
}

// ---- Decoder (shell -> host) ---------------------------------------------------------------
struct Inbound {
  uint16_t kind = 0;
  uint64_t seq = 0;
  uint64_t target = 0;
  // CONNECTED
  uint16_t versionMajor = 0, versionMinor = 0;
  uint64_t capabilities = 0;
  // RELEASE
  uint64_t frameId = 0; uint32_t bufferId = 0;
  // BEGIN_FRAME
  uint64_t sequence = 0, frameTimeNs = 0; uint32_t intervalNs = 0, flags = 0;
  // TARGET_CONFIG
  uint32_t configSeq = 0, logicalWidth = 0, logicalHeight = 0, scale120 = 0; uint8_t configFlags = 0; uint16_t frameRate = 0;
  // input
  uint64_t inputSeq = 0, documentGeneration = 0, timestampNs = 0;
  int32_t x256 = 0, y256 = 0, dx256 = 0, dy256 = 0;
  uint32_t modifiers = 0, code = 0, nativeCode = 0;
  uint16_t buttons = 0, pressure = 0;
  uint8_t pointerKind = 0, button = 0, pointerType = 0, clickCount = 0, deltaMode = 0, phase = 0, momentumPhase = 0;
  bool precise = false;
  uint8_t keyKind = 0;
  int32_t magnification = 0, rotation = 0; uint8_t gestureKind = 0, gesturePhase = 0;
  std::u16string text;
  int32_t replacementStart = -1, replacementEnd = -1, relativeCursor = 0;
  uint16_t selectionStart = 0, selectionEnd = 0;
  struct Underline { uint16_t start, end; uint8_t style; };
  std::vector<Underline> underlines;
  bool keepSelection = false;
  uint32_t dragId = 0; uint8_t dragKind = 0, allowedOps = 0;
};

class Reader {
 public:
  Reader(const uint8_t* p, size_t n) : p_(p), n_(n) {}
  bool ok() const { return !bad_; }
  size_t at() const { return i_; }
  uint8_t u8() { return take(1) ? p_[i_ - 1] : 0; }
  uint16_t u16() { if (!take(2)) return 0; return uint16_t(p_[i_ - 2] | p_[i_ - 1] << 8); }
  uint32_t u32() { if (!take(4)) return 0; uint32_t v = 0; for (int k = 0; k < 4; ++k) v |= uint32_t(p_[i_ - 4 + k]) << (8 * k); return v; }
  int32_t i32() { return int32_t(u32()); }
  uint64_t u64() { if (!take(8)) return 0; uint64_t v = 0; for (int k = 0; k < 8; ++k) v |= uint64_t(p_[i_ - 8 + k]) << (8 * k); return v; }
  bool zeros(size_t n) { if (!take(n)) return false; for (size_t k = i_ - n; k < i_; ++k) if (p_[k]) return false; return true; }
 private:
  bool take(size_t n) { if (bad_ || n_ - i_ < n) { bad_ = true; return false; } i_ += n; return true; }
  const uint8_t* p_; size_t n_; size_t i_ = 0; bool bad_ = false;
};

inline bool validUtf16(const std::u16string& s) {
  for (size_t i = 0; i < s.size(); ++i) {
    char16_t c = s[i];
    if (c >= 0xD800 && c <= 0xDBFF) { if (i + 1 >= s.size() || s[i + 1] < 0xDC00 || s[i + 1] > 0xDFFF) return false; ++i; }
    else if (c >= 0xDC00 && c <= 0xDFFF) return false;
  }
  return true;
}
inline size_t pad8(size_t n) { return (n + 7) & ~size_t(7); }

// Decodes one shell -> host message. Returns nullptr or the reason it is malformed.
inline const char* decodeInbound(const uint8_t* bytes, size_t length, Inbound& m) {
  if (length < HeaderLen) return "short_message";
  if (length > MaxMessage) return "message_too_large";
  Reader r(bytes, length);
  if (r.u32() != Magic) return "bad_magic";
  m.kind = r.u16();
  uint16_t body = r.u16();
  m.seq = r.u64();
  if (m.seq == 0) return "bad_seq";
  if ((m.kind & 0x8000) == 0) return "wrong_direction";
  if (size_t(body) + HeaderLen != length) return "body_length_mismatch";
  if (body % 8) return "bad_body_length";
  auto nz = [](uint64_t v) { return v != 0; };
  auto coord = [](int32_t v) { return v >= -MaxCoord256 && v <= MaxCoord256; };
  auto inputHead = [&]() { m.target = r.u64(); m.inputSeq = r.u64(); m.documentGeneration = r.u64(); };
  auto inputOk = [&]() { return nz(m.target) && nz(m.inputSeq) && nz(m.documentGeneration); };
  size_t fixed = 0;
  switch (m.kind) {
    case Connected: fixed = 16; break;
    case Release: fixed = 24; break;
    case BeginFrame: case TargetConfig: case ImeFinish: fixed = 32; break;
    case Pointer: case Wheel: case Key: case Gesture: case Drag: fixed = 56; break;
    case ImeCancel: fixed = 24; break;
    case ImeSetComposition: case ImeCommit: fixed = 0; break;
    default: return "unknown_kind";
  }
  if (fixed && body != fixed) return "bad_body_length";
  switch (m.kind) {
    case Connected:
      m.versionMajor = r.u16(); m.versionMinor = r.u16();
      if (!r.zeros(4)) return "reserved_not_zero";
      m.capabilities = r.u64();
      if (m.capabilities & ~CapsMask) return "bad_capabilities";
      break;
    case Release: {
      m.target = r.u64(); m.frameId = r.u64(); m.bufferId = r.u32(); uint8_t f = r.u8();
      if (!r.zeros(3)) return "reserved_not_zero";
      if (!nz(m.target)) return "bad_target";
      if (!nz(m.frameId)) return "bad_frame_id";
      if (!m.bufferId) return "bad_buffer_id";
      if (f) return "bad_flags";  // no RELEASE_FENCES agreed by this host
      break;
    }
    case BeginFrame:
      m.target = r.u64(); m.sequence = r.u64(); m.frameTimeNs = r.u64(); m.intervalNs = r.u32(); m.flags = r.u32();
      if (!nz(m.target)) return "bad_target";
      if (!nz(m.sequence)) return "bad_sequence";
      if (m.intervalNs < 1000000 || m.intervalNs > 1000000000) return "bad_interval";
      if (m.flags & ~BeginFrameRepaint) return "bad_flags";
      break;
    case TargetConfig: {
      m.target = r.u64(); m.configSeq = r.u32(); m.logicalWidth = r.u32(); m.logicalHeight = r.u32(); m.scale120 = r.u32();
      uint16_t color = r.u16(); m.configFlags = r.u8();
      if (!r.zeros(1)) return "reserved_not_zero";
      m.frameRate = r.u16();
      if (!r.zeros(2)) return "reserved_not_zero";
      if (!nz(m.target)) return "bad_target";
      if (!m.logicalWidth || m.logicalWidth > MaxDimension) return "bad_logical_width";
      if (!m.logicalHeight || m.logicalHeight > MaxDimension) return "bad_logical_height";
      if (m.scale120 < 120 || m.scale120 > 960) return "bad_scale";
      if (color != 1 && color != 2) return "bad_color_space";
      if (m.configFlags & ~7) return "bad_flags";
      if (!m.frameRate || m.frameRate > 240) return "bad_frame_rate";
      if (!m.configSeq) return "bad_config_seq";
      break;
    }
    case Pointer:
      inputHead(); m.timestampNs = r.u64(); m.x256 = r.i32(); m.y256 = r.i32(); m.modifiers = r.u32(); m.buttons = r.u16();
      r.u16(); /* pointer_id */ m.pressure = r.u16(); m.pointerKind = r.u8(); m.button = r.u8(); m.pointerType = r.u8();
      m.clickCount = r.u8();
      if (!r.zeros(2)) return "reserved_not_zero";
      if (!inputOk()) return "bad_input";
      if (!coord(m.x256) || !coord(m.y256)) return "bad_coordinate";
      if (m.modifiers & ~0xffu) return "bad_modifiers";
      if (m.buttons & ~0x1f) return "bad_buttons";
      if (m.pointerKind < 1 || m.pointerKind > 6) return "bad_pointer_kind";
      if (m.button > 5) return "bad_button";
      if (m.pointerType < 1 || m.pointerType > 3) return "bad_pointer_type";
      if (m.clickCount > 3) return "bad_click_count";
      {
        bool pressed = m.pointerKind == PDown || m.pointerKind == PUp;
        if (pressed != (m.button != BNone)) return "bad_button";
        if ((m.clickCount != 0) != pressed) return "bad_click_count";
      }
      break;
    case Wheel: {
      inputHead(); m.timestampNs = r.u64(); m.x256 = r.i32(); m.y256 = r.i32(); m.dx256 = r.i32(); m.dy256 = r.i32();
      m.modifiers = r.u32(); m.deltaMode = r.u8(); m.phase = r.u8(); m.momentumPhase = r.u8(); uint8_t p = r.u8();
      if (!inputOk()) return "bad_input";
      if (!coord(m.x256) || !coord(m.y256)) return "bad_coordinate";
      if (m.modifiers & ~0xffu) return "bad_modifiers";
      if (m.dx256 < -MaxWheel256 || m.dx256 > MaxWheel256 || m.dy256 < -MaxWheel256 || m.dy256 > MaxWheel256) return "bad_delta";
      if (m.deltaMode > 2 || m.phase > 6 || m.momentumPhase > 6) return "bad_enum";
      if (p > 1) return "bad_bool";
      m.precise = p;
      break;
    }
    case Key: {
      inputHead(); m.timestampNs = r.u64(); m.modifiers = r.u32(); m.code = r.u32(); m.nativeCode = r.u32();
      m.keyKind = r.u8(); uint8_t len = r.u8();
      if (!r.zeros(2)) return "reserved_not_zero";
      char16_t units[4]; for (int k = 0; k < 4; ++k) units[k] = r.u16();
      if (!inputOk()) return "bad_input";
      if (m.modifiers & ~0xffu) return "bad_modifiers";
      if (m.keyKind < 1 || m.keyKind > 3) return "bad_key_kind";
      uint32_t page = m.code >> 16;
      if (page != 0 && page != 7 && page != 0x0c) return "bad_key_code";
      if (len > 4) return "text_too_long";
      for (int k = len; k < 4; ++k) if (units[k]) return "unused_slot_not_zero";
      m.text.assign(units, units + len);
      if (m.keyKind == KUp && len) return "bad_key_text";
      if (!validUtf16(m.text)) return "bad_utf16";
      break;
    }
    case Gesture:
      inputHead(); m.timestampNs = r.u64(); m.x256 = r.i32(); m.y256 = r.i32(); m.modifiers = r.u32();
      m.magnification = r.i32(); m.rotation = r.i32(); m.gestureKind = r.u8(); m.gesturePhase = r.u8();
      if (!r.zeros(2)) return "reserved_not_zero";
      if (!inputOk()) return "bad_input";
      if (!coord(m.x256) || !coord(m.y256)) return "bad_coordinate";
      if (m.modifiers & ~0xffu) return "bad_modifiers";
      if (m.magnification < -10 * 65536 || m.magnification > 10 * 65536) return "bad_magnification";
      if (m.rotation < -360000 || m.rotation > 360000) return "bad_rotation";
      if (m.gestureKind < 1 || m.gestureKind > 3 || m.gesturePhase < 1 || m.gesturePhase > 4) return "bad_enum";
      break;
    case ImeSetComposition: {
      if (body < 40) return "bad_body_length";
      inputHead(); m.replacementStart = r.i32(); m.replacementEnd = r.i32(); uint16_t len = r.u16();
      m.selectionStart = r.u16(); m.selectionEnd = r.u16(); uint8_t count = r.u8();
      if (!r.zeros(1)) return "reserved_not_zero";
      if (len > 1024) return "text_too_long";
      if (count > 16) return "too_many_underlines";
      if (size_t(body) != 40 + pad8(2 * size_t(len)) + 8 * size_t(count)) return "bad_body_length";
      m.text.resize(len);
      for (uint16_t k = 0; k < len; ++k) m.text[k] = r.u16();
      if (!r.zeros(pad8(2 * size_t(len)) - 2 * size_t(len))) return "reserved_not_zero";
      for (uint8_t k = 0; k < count; ++k) {
        Inbound::Underline u{r.u16(), r.u16(), r.u8()};
        if (!r.zeros(3)) return "reserved_not_zero";
        if (u.style > 2) return "bad_underline_style";
        if (u.start >= u.end || u.end > len) return "bad_underline";
        m.underlines.push_back(u);
      }
      if (!inputOk()) return "bad_input";
      if (!validUtf16(m.text)) return "bad_utf16";
      if (m.selectionStart > m.selectionEnd || m.selectionEnd > len) return "bad_selection";
      break;
    }
    case ImeCommit: {
      if (body < 40) return "bad_body_length";
      inputHead(); m.replacementStart = r.i32(); m.replacementEnd = r.i32(); m.relativeCursor = r.i32();
      uint16_t len = r.u16();
      if (!r.zeros(2)) return "reserved_not_zero";
      if (len < 1 || len > 1024) return "bad_text_length";
      if (size_t(body) != 40 + pad8(2 * size_t(len))) return "bad_body_length";
      m.text.resize(len);
      for (uint16_t k = 0; k < len; ++k) m.text[k] = r.u16();
      if (!r.zeros(pad8(2 * size_t(len)) - 2 * size_t(len))) return "reserved_not_zero";
      if (!inputOk()) return "bad_input";
      if (!validUtf16(m.text)) return "bad_utf16";
      if (m.relativeCursor < -65536 || m.relativeCursor > 65536) return "bad_relative_cursor";
      break;
    }
    case ImeFinish: {
      inputHead(); uint8_t keep = r.u8();
      if (!r.zeros(7)) return "reserved_not_zero";
      if (keep > 1) return "bad_bool";
      m.keepSelection = keep;
      if (!inputOk()) return "bad_input";
      break;
    }
    case ImeCancel:
      inputHead();
      if (!inputOk()) return "bad_input";
      break;
    case Drag:
      inputHead(); m.timestampNs = r.u64(); m.x256 = r.i32(); m.y256 = r.i32(); m.modifiers = r.u32(); m.dragId = r.u32();
      m.dragKind = r.u8(); m.allowedOps = r.u8();
      if (!r.zeros(6)) return "reserved_not_zero";
      if (!inputOk()) return "bad_input";
      if (!coord(m.x256) || !coord(m.y256)) return "bad_coordinate";
      if (!m.dragId) return "bad_drag_id";
      if (m.dragKind < 1 || m.dragKind > 4) return "bad_enum";
      if (m.allowedOps > 7) return "bad_drag_ops";
      break;
  }
  if (m.kind == ImeSetComposition || m.kind == ImeCommit) {
    if (m.replacementStart != -1 || m.replacementEnd != -1) {
      if (m.replacementStart < 0 || m.replacementEnd < m.replacementStart || m.replacementEnd > (1 << 20)) return "bad_replacement_range";
    }
  }
  if (!r.ok()) return "short_message";
  if (r.at() != length) return "trailing_bytes";
  return nullptr;  // valid
}

}  // namespace axio::v2
