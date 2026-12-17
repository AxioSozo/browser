// AxioSozo Native: Chromium (CEF 156) engine host on engine-surface-v2.
//
// One process per identity (contract §16), started, watched and ended by the shell's
// supervisor (crates/native-engine) from its pin:
//   argv   --profile <dir> (and, test builds only, the --test-* options: README)
//   fd 3   the control channel, axio-control/1 (contract §21): the first line is
//          init {cmd, token, identity, protocol, surface: {token, service | fd}}; the host
//          answers hello, then heartbeats; commands and events are one JSON object per line,
//          every field checked (README "Control channel"). Events are written by
//          ControlWriter's thread.
//   fd 4   (Linux) the surface channel; on macOS its Mach service name comes in init.
// Frames, buffers, input, cursor, text input and heartbeats travel on the surface channel
// (wire.hpp, platform layer). Commits, first paint, lifecycle and page-driven state on the
// control channel. Test builds write their own diagnostics (eval answers, lifecycle traces,
// accessibility updates) to <test dir>/results.jsonl, never to the channel.
//
// The rules this file keeps (contract section in brackets):
//   - every frame is stamped with the generation of the document whose pixels it carries;
//     after a commit, frames keep the previous document's generation (the shell releases them
//     unseen) until the new document has painted; first_paint goes out right after the first
//     frame stamped with the new generation [§7.1, §7.2, §16];
//   - input of another document is dropped and acknowledged as dropped [§11];
//   - a `restore` loads an opaque blank page and then location.replace with the address as a
//     JSON string literal; the blank commit is never reported [§15.5];
//   - the host ends only on the shell's `quit` (or the shell's end): an idle engine is the
//     shell's decision (T3, Shell::stop_idle_hosts), and the supervisor ends its tree;
//   - nothing the shell sends is trusted before validation; the UI thread never writes a pipe.
#include "host.hpp"

#include <fcntl.h>
#include <signal.h>
#include <unistd.h>
#include <algorithm>
#include <array>
#include <atomic>
#include <cmath>
#include <deque>
#include <functional>
#include <map>
#include <memory>
#include <set>
#include <string>
#include <vector>

#include "include/capi/cef_accessibility_handler_capi.h"
#include "include/capi/cef_command_line_capi.h"
#include "include/capi/cef_context_menu_handler_capi.h"
#include "include/capi/cef_devtools_message_observer_capi.h"
#include "include/capi/cef_dialog_handler_capi.h"
#include "include/capi/cef_display_handler_capi.h"
#include "include/capi/cef_dom_capi.h"
#include "include/capi/cef_download_handler_capi.h"
#include "include/capi/cef_frame_handler_capi.h"
#include "include/capi/cef_image_capi.h"
#include "include/capi/cef_jsdialog_handler_capi.h"
#include "include/capi/cef_keyboard_handler_capi.h"
#include "include/capi/cef_life_span_handler_capi.h"
#include "include/capi/cef_load_handler_capi.h"
#include "include/capi/cef_navigation_entry_capi.h"
#include "include/capi/cef_permission_handler_capi.h"
#include "include/capi/cef_registration_capi.h"
#include "include/capi/cef_render_handler_capi.h"
#include "include/capi/cef_render_process_handler_capi.h"
#include "include/capi/cef_request_handler_capi.h"
#include "include/capi/cef_ssl_status_capi.h"
#include "include/capi/cef_v8_capi.h"
#include "include/capi/cef_values_capi.h"

#include "../a11y_core.hpp"
#include "../core/cef_util.hpp"
#include "control.hpp"
#include "platform.hpp"
#include "wire.hpp"

namespace axio::v2 {

using cef::Ref;
using cef::utf8;
using cef::view;
using json::Value;

static constexpr uint64_t MaxId = 9007199254740991ULL;
static constexpr size_t MaxTargets = 64;
static constexpr size_t MaxUrl = 8192;
static constexpr int RingSize = 3;  // content buffers per target (contract limit 6)
static constexpr int PopupRingSize = 2;

// ---- Configuration (argv from the pin, init line from the shell) -------------------------
struct InitConfig {
  uint32_t identity = 0;
  std::string profile;   // root cache path (--profile, from the pin); empty: in-memory
  // Test-only (AXIO_TEST_HOOKS builds; refused otherwise).
  bool mockKeychain = false;
  bool mapHosts = false;  // every host name resolves to 127.0.0.1: tests reach only the local fixture
  int firstPaintSkip = 1;
  std::string testDir;    // where test diagnostics go (results.jsonl)
};
static InitConfig init;
static uint64_t agreed = 0;
static int control_ = -1;  // the socket at fd 3, moved to a CLOEXEC descriptor
static void startChannels();
static ControlWriter writer;
static ControlWriter testLog;  // test builds: <test dir>/results.jsonl
static std::atomic<bool> quitting{false};
static bool quitAsked = false;
static int pendingCreates = 0;
static uint64_t nextFrameId = 1;
static uint64_t lastReq = 0;  // page-driven request ids, increasing (an answer names one)
static uint64_t heartbeatSeq = 0, controlBeat = 0;
static std::string quitReason;
// Status of a failure that ended the loop (65 control framing, 66 surface channel): the
// shutdown path exits with it, so a fast shutdown never turns a failure into status 0.
static std::atomic<int> failureStatus{0};
static void noteFailure(int status) { int none = 0; failureStatus.compare_exchange_strong(none, status); }

#ifdef AXIO_TEST_HOOKS
static constexpr bool TestHooks = true;
#else
static constexpr bool TestHooks = false;
#endif

// ---- Events -------------------------------------------------------------------------------
// Every line is an axio-control/1 event with exactly the schema's fields (the shell refuses
// any other field or kind and ends the host): native-engine `schema.rs`.
static void emit(uint64_t target, EventClass cls, const std::string& kind, Value fields, const std::string& key = {}) {
  fields["event"] = kind;
  if (target) fields["target"] = target;
  writer.emit(target, cls, json::write(fields), key.empty() ? kind : key);
}
static void critical(uint64_t target, const std::string& kind, Value fields = json::emptyObject()) {
  emit(target, EventClass::Critical, kind, std::move(fields));
}
// The answer to a shell command with an id (create, navigate, reload): exactly once.
static void completed(uint64_t id, bool ok, const std::string& error = {}) {
  if (!id) return;
  Value v = json::object({{"id", id}, {"ok", ok}});
  if (!ok && !error.empty()) v["error"] = error.substr(0, 64);
  critical(0, "completed", std::move(v));
}
// Test builds: a diagnostic line in <test dir>/results.jsonl (never on the channel). `cls`
// Log lines may be dropped under pressure (a ring of 256 per target), like before.
static void testNote(uint64_t target, const std::string& kind, Value fields = json::emptyObject(),
                     EventClass cls = EventClass::Log) {
  if (!TestHooks || init.testDir.empty()) return;
  fields["event"] = kind;
  if (target) fields["target"] = target;
  fields["t"] = double(plat::nowNs());
  testLog.emit(target, cls, json::write(fields), kind);
}
static void hostFault(const std::string& reason) {
  // The shell sent something an honest shell never sends; the host refuses to go on.
  critical(0, "fatal", json::object({{"reason", ("bad_command: " + reason).substr(0, 256)}}));
  writer.drain(500);
  fprintf(stderr, "AXIO_CEF2 bad_command %s\n", reason.c_str());
  plat::armExitWatchdog(0.5, 65, "bad_command");
  _exit(65);
}

// ---- Targets ------------------------------------------------------------------------------
struct Slot {
  plat::Buffer* buffer = nullptr;
  uint32_t id = 0, width = 0, height = 0;
  uint64_t frameId = 0;  // in flight while != 0
  bool retire = false;
};
struct Ring {
  std::vector<Slot> slots;
  double tokens = 4, lastNs = 0;  // frame-rate bucket (contract §7.4, never above the config's rate)
};
struct ViewConfig { uint32_t seq = 0, width = 0, height = 0, scale = 120; uint8_t flags = 0; uint16_t rate = 60; };
struct Target {
  uint64_t id = 0;
  cef_browser_t* browser = nullptr;
  int browserId = 0;
  bool closing = false;
  uint64_t createCommand = 0;
  // Navigation record as the host knows it.
  uint64_t iconRequested = 0;
  int bestIconSide = 0;
  size_t bestIconIndex = 0;
  uint64_t zoomGen = 0;
  int zoomPercent = 0;
  uint64_t committedGen = 1, shownGen = 1, pendingGen = 0;
  bool painted = false;
  int skip = 0;
  std::string committedUrl, committedOrigin;
  std::string currentUrl;  // the committed document's address now (same-document changes included)
  int committedError = 0;  // the committed document is Chromium's error page for this net error
  // The shell's navigations, oldest first (axio-control `nav`). Each `create`, `navigate`
  // and `reload` is issued as DevTools `Page.navigate` and is one record until Chromium
  // answers it (whose navigation, below). Never matched by address or by order.
  struct Nav {
    uint64_t nav = 0, command = 0;
    std::string cause, url;  // url: as the shell asked (a reload: the entry's address)
    bool reload = false;     // Chromium's reload of the entry shown (not Page.navigate)
    bool ready = false;      // Chromium named its loader: its document commits next
    bool readyError = false; // ... an error document (the answer named a net error)
    std::string loader;      // Chromium's own identity of the navigation (devtools token)
  };
  std::deque<Nav> navs;
  std::deque<std::string> endedLoaders;  // records ended without a document (bounded): never commit
  // Commands for this target that came while its browser was being made, in order (bounded).
  std::deque<std::function<void(Target*)>> waiting;
  std::deque<uint64_t> waitingIds;  // their command ids (answered `closed` if they never run)
  // Shell navigations Chromium ended without a document a moment ago (their address as
  // Chromium reports it is unknown): CEF's OnLoadError for that abort is not the page's.
  std::deque<std::pair<std::string, int64_t>> shellAborts;
  uint64_t restoreNav = 0;  // the restore route's navigation (its own record, below)
  // Page-driven state reported as latest-state (§7.4): security of the committed document,
  // load progress, pop-ups refused in this document (a count, `notice`).
  bool secure = false;
  double progress = 0;
  uint64_t popups = 0;
  // The pending `new_window` request of this document (§7.4: one per kind and target), 0: none.
  uint64_t popupReq = 0;
  bool lastGesture = false, lastRedirect = false;
  // Restore route (§15.5).
  enum class Restore { None, Blank, Replacing } restore = Restore::None;
  std::string restoreUrl;
  uint64_t restoreCommand = 0;
  uint64_t restoreEpoch = 0;
  // First-paint evidence from the DevTools protocol (Page domain, no remote port).
  cef_registration_t* devtools = nullptr;
  // Pairing by identity: every CEF commit (OnLoadStart, or OnLoadError for an error page)
  // asks which document the main frame now holds (Page.getFrameTree) and binds that loader
  // to its generation when it is that commit's document (URL at commit, or the same origin
  // after the document changed its own address). Evidence is keyed by loader.
  std::string mainFrame;                         // DevTools id of the main frame (Page.getFrameTree)
  std::deque<std::array<std::string, 3>> early;  // (frameId, loaderId, name) before mainFrame is known
  std::map<std::string, uint64_t> genOf;         // loader -> generation (0: a document the shell never sees)
  std::deque<std::string> boundOrder;            // bound loaders, oldest first (bounded)
  std::map<uint64_t, std::string> expectUrl;     // generation -> URL its document must have (bounded)
  std::string pendingLoader;                     // loader bound to pendingGen
  std::deque<std::string> unbound;               // main-frame documents committed (DevTools) that no CEF
                                                 // commit has claimed yet: frames and input are held
  std::deque<std::string> paintedLoaders, readyLoaders;  // firstPaint / DOMContentLoaded seen
  std::string currentLoader;                     // main frame's newest committed document (DevTools)
  std::map<std::string, std::string> navigatedUrl;  // loader -> URL at commit (Page.frameNavigated), bounded
  std::deque<std::string> navigatedOrder;
  std::deque<std::string> renamedLoaders;        // documents that changed their own address (same document)
  uint64_t probeGen = 0, probeOkGen = 0;         // the frame-callback probe (documents that paint nothing)
  int pairingTries = 0;
  // View.
  std::deque<ViewConfig> configs;  // last 8 the shell sent
  bool hasConfig = false;
  ViewConfig config;
  bool shown = true;   // the shell's newest `visible` (create) or `visibility` (§21.9 item 1)
  bool hidden = true;  // hidden by either: `visibility` false, or TARGET_CONFIG not visible or occluded
  // Lifecycle (contract §21.9): frozen only on the shell's `freeze` (see freezeAsked).
  bool frozen = false, loading = false, capture = false;
  bool mediaOk = false, webAudioOk = false, attachOk = false, serviceWorkerOk = false, discoverOk = false;  // the domains answered
  uint64_t freezes = 0, thaws = 0;
  int64_t loadStartedMs = 0;  // when the current load began
  // "<session>/<id>": playing players, running realtime contexts; a worker's open WebSockets
  // and EventSources.
  std::set<std::string> playing, audioContexts, sockets, eventSources;
  // The renderer hook's report per frame (CEF frame identifier): its current document's
  // connections, shared workers, waits, and origin (renderer.cc, LifeHook).
  struct FrameLife { int conn = 0, waits = 0; std::string origin; };
  std::map<std::string, std::string> sharedWorkers;  // running shared workers (DevTools target id) -> origin
  std::map<std::string, FrameLife> frameLife;
  uint64_t lifeSeq = 0;              // the freeze's question to the frames ("axio.life?")
  std::set<std::string> lifeAsked;   // frames that have not answered it yet, and "w:<session>"
                                     // for workers whose early sockets are being counted
  std::map<std::string, int> workerReady;  // worker sessions: 0 `Network` not on yet, 1 on and its
                                           // early sockets not counted yet, 2 counted
  bool connWas = false;              // a connection was open at the last look
  int64_t connEndMs = 0;             // when the last one ended (LingerMs)
  std::map<std::string, int64_t> frameNavs;  // frames (not the main one) navigating: since when
  bool audioOverflow = false, trackOverflow = false;  // past LifeTrackMax: counted as awake until the main frame navigates
  std::map<std::string, std::string> sessions;        // flattened child sessions -> target type
  std::set<std::string> serviceWorkers;               // versions running or starting that control the page
  std::string lastLife;                                // last lifecycle sent (not repeated)
  Ring content, popup;
  bool starved = false;
  bool popupShown = false;
  cef_rect_t popupRect{};
  // Input.
  uint64_t lastInputSeq = 0;
  uint8_t textMode = TmNone;
  bool editable = false, password = false, composing = false;
  cef_text_input_mode_t inputMode = CEF_TEXT_INPUT_MODE_DEFAULT;
  Rect caret{};
  bool textDirty = false;
  uint16_t cursor = 1;
  bool cursorDirty = false;
  // Accessibility.
  ax::Mirror mirror;
  bool a11y = false, a11yScheduled = false;
  // Counters for tests.
  uint64_t framesSent = 0, framesStale = 0, framesSkipped = 0, inputsDropped = 0;
};
static std::map<uint64_t, Target*> targets;
static std::map<int, Target*> byBrowser;
static std::deque<Target*> creating;  // CEF creates browsers asynchronously, in order
static constexpr size_t WaitingMax = 16;  // commands waiting for a browser being made, per target
// Commands that waited for a browser that will never run them: answered (closed).
static void dropWaiting(Target* t, const char* why) {
  for (uint64_t id : t->waitingIds) completed(id, false, why);
  t->waiting.clear();
  t->waitingIds.clear();
}

static Target* targetOf(cef_browser_t* browser) {
  if (!browser) return nullptr;
  auto it = byBrowser.find(browser->get_identifier(browser));
  return it == byBrowser.end() ? nullptr : it->second;
}
static cef_browser_host_t* hostOf(Target* t) { return t && t->browser ? t->browser->get_host(t->browser) : nullptr; }
#define WITH_HOST(t, h) \
  cef_browser_host_t* h = hostOf(t); \
  ::axio::cef::Held held_##h{h ? &h->base : nullptr}; \
  if (h)

// ---- URLs ---------------------------------------------------------------------------------
static std::string lower(std::string s) { for (char& c : s) c = char(tolower((unsigned char)c)); return s; }
static std::string schemeOf(const std::string& url) {
  size_t colon = url.find(':');
  if (colon == std::string::npos || colon == 0) return {};
  for (size_t i = 0; i < colon; ++i) {
    char c = url[i];
    if (!(isalnum((unsigned char)c) || c == '+' || c == '-' || c == '.')) return {};
  }
  return lower(url.substr(0, colon));
}
// Origin of a canonical http(s) URL as Chromium serialises it; "null" for every other scheme.
static std::string originOf(const std::string& url) {
  std::string scheme = schemeOf(url);
  if (scheme != "http" && scheme != "https") return "null";
  size_t start = scheme.size() + 3;
  if (url.compare(scheme.size(), 3, "://") != 0) return "null";
  size_t end = url.find_first_of("/?#", start);
  std::string authority = url.substr(start, end == std::string::npos ? std::string::npos : end - start);
  size_t at = authority.rfind('@');
  if (at != std::string::npos) authority = authority.substr(at + 1);
  return scheme + "://" + authority;
}
static bool noControl(const std::string& s) {
  for (unsigned char c : s) if (c < 0x20 || c == 0x7f) return false;
  return true;
}
static bool shellUrl(const std::string& url) {
  if (url.empty() || url.size() > MaxUrl || !noControl(url) || !json::validUtf8(url)) return false;
  if (url == "about:blank") return true;
  std::string scheme = schemeOf(url);
  return (scheme == "http" || scheme == "https") && url.compare(scheme.size(), 3, "://") == 0;
}
// The address as a JavaScript string literal: every unit outside printable ASCII, and the
// characters that could end a literal or a script element, as \uXXXX. Never spliced raw.
std::string jsStringLiteral(const std::string& utf8Text) {
  std::u16string units = json::toUtf16(utf8Text);
  std::string out = "\"";
  for (char16_t u : units) {
    bool plain = u >= 0x20 && u < 0x7f && u != '"' && u != '\\' && u != '<' && u != '>' && u != '&' && u != '\'' &&
                 u != '`' && u != '/';
    if (plain) { out.push_back(char(u)); continue; }
    char buffer[8];
    snprintf(buffer, sizeof(buffer), "\\u%04x", unsigned(u));
    out += buffer;
  }
  return out + "\"";
}

// ---- Surface sends ------------------------------------------------------------------------
// Heartbeats from the UI thread, once a second: the surface channel's (§15, hang detection)
// and the control channel's (the supervisor's watchdog: `host_unresponsive`).
static void fatalEnd(int status, const std::string& reason, double within);
static void heartbeat() {
  if (quitting || plat::surfaceFailed()) return;
  // Critical lines over 64 MiB not yet read (control.hpp): the shell is gone or stuck; the
  // host ends (its own lines, `fatal` included, are written ahead of the backlog).
  if (writer.failed()) { fatalEnd(65, "control_backlog", 3); return; }
  plat::surfaceSend(heartbeatMsg(++heartbeatSeq, plat::nowNs()));
  critical(0, "heartbeat", json::object({{"n", double(++controlBeat)}}));
  cef::postUI(heartbeat, 1000);
}

static void sendTextInput(Target* t) {
  if (!t->textDirty || !(agreed & CapIme)) { t->textDirty = false; return; }
  t->textDirty = false;
  uint8_t mode = TmNone;
  if (t->password) mode = TmPassword;
  else if (t->editable) {
    switch (t->inputMode) {
      case CEF_TEXT_INPUT_MODE_NONE: mode = TmNone; break;
      case CEF_TEXT_INPUT_MODE_TEL: mode = TmTel; break;
      case CEF_TEXT_INPUT_MODE_URL: mode = TmUrl; break;
      case CEF_TEXT_INPUT_MODE_EMAIL: mode = TmEmail; break;
      case CEF_TEXT_INPUT_MODE_NUMERIC: case CEF_TEXT_INPUT_MODE_DECIMAL: mode = TmNumber; break;
      case CEF_TEXT_INPUT_MODE_SEARCH: mode = TmSearch; break;
      default: mode = TmText;
    }
  }
  Rect caret = t->caret;
  auto clamp = [](int32_t v) { return std::max<int32_t>(-int32_t(MaxDimension) * 2, std::min<int32_t>(int32_t(MaxDimension) * 2, v)); };
  caret.x = clamp(caret.x); caret.y = clamp(caret.y);
  caret.width = std::max(0, std::min<int32_t>(caret.width, int32_t(MaxDimension) * 2));
  caret.height = std::max(0, std::min<int32_t>(caret.height, int32_t(MaxDimension) * 2));
  plat::surfaceSend(textInputMsg(t->id, t->committedGen, t->lastInputSeq, caret, mode, t->composing));
}
// Latest-state on the surface channel: at most once per frame interval (contract §7.4 rule 3).
static bool latestScheduled = false;
static void flushLatest() {
  latestScheduled = false;
  for (auto& [id, t] : targets) {
    if (t->cursorDirty) {
      t->cursorDirty = false;
      plat::surfaceSend(cursorMsg(t->id, t->committedGen, t->cursor));
    }
    sendTextInput(t);
  }
}
static void scheduleLatest() {
  if (latestScheduled) return;
  latestScheduled = true;
  cef::postUI(flushLatest, 16);
}

// ---- Frames -------------------------------------------------------------------------------
static uint32_t nextBufferId(Target* t) {
  uint32_t id = 1;
  for (;;) {
    bool used = false;
    for (Ring* r : {&t->content, &t->popup})
      for (auto& s : r->slots) used |= s.id == id;
    if (!used) return id;
    ++id;
  }
}
static uint32_t roundUp(uint32_t v) { return std::min<uint32_t>(MaxDimension, (v + 255) & ~255u); }
// A free buffer of at least width x height, registering one if the ring has room.
static Slot* acquire(Target* t, Ring& ring, uint8_t role, uint32_t width, uint32_t height, int limit) {
  // Buffers much larger than needed (after a shrink) retire when free.
  for (auto& s : ring.slots)
    if (!s.retire && (s.width < width || s.height < height || uint64_t(s.width) * s.height > 4ull * roundUp(width) * roundUp(height)))
      s.retire = true;
  for (auto it = ring.slots.begin(); it != ring.slots.end();) {
    if (it->retire && !it->frameId) {
      plat::surfaceSend(bufferRemoveMsg(t->id, it->id));
      plat::bufferDestroy(it->buffer);
      it = ring.slots.erase(it);
    } else ++it;
  }
  for (auto& s : ring.slots)
    if (!s.retire && !s.frameId && s.width >= width && s.height >= height) return &s;
  if (int(ring.slots.size()) >= limit) return nullptr;
  Slot s;
  s.width = roundUp(width);
  s.height = roundUp(height);
  plat::BufferInfo info;
  long long handle = -1;
  std::vector<int> fds;
  s.buffer = plat::bufferCreate(s.width, s.height, info, handle, fds);
  if (!s.buffer) return nullptr;
  s.id = nextBufferId(t);
  plat::surfaceSend(bufferAddMsg(t->id, info.totalBytes, info.modifier, s.id, s.width, s.height, role, info.storage,
                                 info.planeCount, info.planes),
                    handle, fds);
  ring.slots.push_back(s);
  return &ring.slots.back();
}
// The newest config the shell sent whose physical size this frame has (contract §7.1 step 7).
static const ViewConfig* configFor(Target* t, int width, int height) {
  for (auto it = t->configs.rbegin(); it != t->configs.rend(); ++it) {
    double w = double(it->width) * it->scale / 120.0, h = double(it->height) * it->scale / 120.0;
    if (std::fabs(width - w) <= 1.0 && std::fabs(height - h) <= 1.0 && width <= int(std::ceil(w)) && height <= int(std::ceil(h)))
      return &*it;
  }
  return nullptr;
}
static bool takeToken(Target* t, Ring& ring) {
  double now = double(plat::nowNs());
  double rate = std::max<double>(1, t->config.rate);
  if (ring.lastNs > 0) ring.tokens = std::min(4.0, ring.tokens + (now - ring.lastNs) * rate / 1e9);
  ring.lastNs = now;
  if (ring.tokens < 1) return false;
  ring.tokens -= 1;
  return true;
}
static void invalidate(Target* t) {
  WITH_HOST(t, h) h->invalidate(h, PET_VIEW);
}

static bool framesHeld(Target* t);
static void sendFrame(Target* t, uint8_t role, int width, int height, const cef_accelerated_paint_info_t* info,
                      const void* pixels) {
  if (t->closing || !t->hasConfig || t->hidden || plat::surfaceFailed() || width <= 0 || height <= 0) return;
  if (framesHeld(t)) { ++t->framesSkipped; return; }  // a document no commit has claimed yet
  if (role == RolePopup && !(agreed & CapPopupSurfaces)) return;
  const ViewConfig* config = role == RoleContent ? configFor(t, width, height) : &t->configs.back();
  if (!config) { ++t->framesSkipped; return; }  // painted for a size the shell no longer has
  // Between a commit and its first paint a capture may show the old document or the new one,
  // and nothing in it says which: such frames are not sent at all, so no frame ever carries
  // the new document's pixels under the old generation. The shell keeps its cover meanwhile.
  if (role == RoleContent && t->pendingGen && !(t->painted && t->skip == 0)) {
    ++t->framesSkipped;
    if (t->painted) {  // paint evidence is in: the next capture after this one is the first paint
      --t->skip;
      invalidate(t);
    }
    return;
  }
  Ring& ring = role == RoleContent ? t->content : t->popup;
  if (!takeToken(t, ring)) {
    ++t->framesSkipped;
    t->starved = true;
    cef::postUI([id = t->id] { auto it = targets.find(id); if (it != targets.end() && it->second->starved) { it->second->starved = false; invalidate(it->second); } }, 1000 / std::max<int>(1, t->config.rate) + 1);
    return;
  }
  Slot* slot = acquire(t, ring, role, uint32_t(width), uint32_t(height), role == RoleContent ? RingSize : PopupRingSize);
  if (!slot) { ++t->framesSkipped; t->starved = true; return; }  // backpressure: no released buffer
  uint64_t paintNs = plat::nowNs();
  bool copied = info ? plat::copyTexture(slot->buffer, info, width, height) : plat::copyPixels(slot->buffer, pixels, width, height);
  if (!copied) { ++t->framesSkipped; return; }
  // Which document these pixels show (contract §7.1 step 10, §16).
  uint64_t gen = t->shownGen;
  bool firstPaint = false;
  if (role == RoleContent && t->pendingGen) {  // painted, skip spent (checked above)
    gen = t->pendingGen;
    firstPaint = true;
  }
  if (role == RolePopup && t->pendingGen) return;  // no popup over a document not yet on screen
  FrameFields f;
  f.target = t->id;
  f.frameId = nextFrameId++;
  f.documentGeneration = f.navigationGeneration = gen;
  f.inputSeq = t->lastInputSeq;
  f.paintNs = paintNs;
  f.sendNs = plat::nowNs();
  f.identity = init.identity;
  f.bufferId = slot->id;
  f.configSeq = config->seq;
  f.role = role;
  f.contentWidth = uint32_t(width);
  f.contentHeight = uint32_t(height);
  f.logicalWidth = config->width;
  f.logicalHeight = config->height;
  f.scale120 = config->scale;
  if (role == RolePopup) {
    f.popupX = std::max(-int(MaxDimension), std::min<int>(int(MaxDimension), t->popupRect.x));
    f.popupY = std::max(-int(MaxDimension), std::min<int>(int(MaxDimension), t->popupRect.y));
    f.logicalWidth = config->width;
    f.logicalHeight = config->height;
  }
  slot->frameId = f.frameId;
  plat::surfaceSend(frameMsg(f));
  ++t->framesSent;
  if (gen != t->committedGen) ++t->framesStale;
  if (firstPaint) {
    t->shownGen = t->pendingGen;
    t->pendingGen = 0;
    t->painted = false;
    critical(t->id, "first_paint", json::object({{"gen", t->shownGen}}));
    testNote(t->id, "first_paint_frame", json::object({{"gen", t->shownGen}, {"frame_id", f.frameId}}), EventClass::Critical);
  }
}

static void onRelease(const Inbound& m) {
  auto it = targets.find(m.target);
  if (it == targets.end()) return;  // closed meanwhile
  Target* t = it->second;
  for (Ring* ring : {&t->content, &t->popup})
    for (auto& s : ring->slots)
      if (s.id == m.bufferId && s.frameId == m.frameId) {
        s.frameId = 0;
        if (t->starved) { t->starved = false; invalidate(t); }
        return;
      }
  // A RELEASE for a frame this host never sent: the shell is broken.
  hostFault("bad_release");
}

// ---- Commits and first paint ---------------------------------------------------------------
// Which document a frame shows (contract §7.1 step 10, §16). A generation's document is
// identified by its DevTools loader, never by counting commits:
//  - each CEF commit records the URL its document must have and asks Page.getFrameTree; the
//    reply's loader is bound to the generation when it is that document: the frame tree's
//    URL or the loader's URL at commit (frameNavigated) matches, or the loader's document
//    has changed its own address since (navigatedWithinDocument) and is of the same origin.
//    Retried while none holds, e.g. before the session follows a cross-process swap;
//  - a main-frame document DevTools reports committed (lifecycle "init"/"commit",
//    frameNavigated) that no CEF commit has claimed yet holds this tab's frames and input:
//    the renderer can commit and paint a moment before CEF's OnLoadStart, and an error page
//    or a failed restore commits with no OnLoadStart at all;
//  - the pending generation is painted when its own loader reports firstPaint or
//    firstContentfulPaint (sent after the frame was presented), or, for a document that is
//    parsed (DOMContentLoaded) without having painted anything of its own (empty,
//    about:blank, a page that is only a frame of another site, whatever that frame still
//    loads), when a three-frame callback chain run in an isolated world of that document
//    resolves and the frame tree still shows that loader.
static void sendDevtools(Target* t, const std::string& message);
enum DevtoolsCall : int { CallFrameTree = 1, CallWorld = 2, CallRaf = 3, CallVerify = 4 };
static int callId(DevtoolsCall kind, uint64_t gen) { return int(kind) << 24 | int(gen & 0xffffff); }
static bool contains(const std::deque<std::string>& d, const std::string& v) { return std::find(d.begin(), d.end(), v) != d.end(); }
static void remember(std::deque<std::string>& d, const std::string& v, size_t limit) {
  if (contains(d, v)) return;
  d.push_back(v);
  while (d.size() > limit) d.pop_front();
}
static std::string withoutFragment(const std::string& url) {
  size_t hash = url.find('#');
  return hash == std::string::npos ? url : url.substr(0, hash);
}
static const char* const ErrorDocumentUrl = "chrome-error://chromewebdata/";

static void checkPainted(Target* t) {
  if (!t->pendingGen || t->painted || t->pendingLoader.empty()) return;
  bool byPaint = contains(t->paintedLoaders, t->pendingLoader);
  bool byFrames = t->probeOkGen == t->pendingGen;
  if (!byPaint && !byFrames) return;
  t->painted = true;
  // A paint event is sent after its frame was presented; the probe only shows that the
  // document's frames were submitted, so its first stamped frame is one later.
  if (!byPaint) t->skip += 1;
  invalidate(t);  // a capture requested after the evidence
}
static void maybeProbe(Target* t) {
  if (!t->pendingGen || t->painted || t->pendingLoader.empty() || t->probeGen == t->pendingGen) return;
  if (!contains(t->readyLoaders, t->pendingLoader) || contains(t->paintedLoaders, t->pendingLoader)) return;
  t->probeGen = t->pendingGen;
  Value params = json::object({{"frameId", t->mainFrame}, {"worldName", "axio-first-frame"}, {"grantUniveralAccess", false}});
  sendDevtools(t, json::write(json::object({{"id", callId(CallWorld, t->pendingGen)}, {"method", "Page.createIsolatedWorld"},
                                            {"params", params}})));
}
static void bindLoader(Target* t, uint64_t gen, const std::string& loader) {
  t->genOf[loader] = gen;
  t->boundOrder.erase(std::remove(t->boundOrder.begin(), t->boundOrder.end(), loader), t->boundOrder.end());
  t->boundOrder.push_back(loader);
  while (t->boundOrder.size() > 32) { t->genOf.erase(t->boundOrder.front()); t->boundOrder.pop_front(); }
  // This document and every main-frame document committed before it are accounted for.
  auto it = std::find(t->unbound.begin(), t->unbound.end(), loader);
  if (it != t->unbound.end()) {
    t->unbound.erase(t->unbound.begin(), it + 1);
    if (t->unbound.empty()) invalidate(t);
  }
  if (gen && gen == t->pendingGen) {
    t->pendingLoader = loader;
    checkPainted(t);
    maybeProbe(t);
  }
}
// A CEF commit (gen 0: one the shell never sees) whose document must have `expected`.
static void requestPairing(Target* t, uint64_t gen, const std::string& expected) {
  t->expectUrl[gen] = expected;
  while (t->expectUrl.size() > 8) t->expectUrl.erase(t->expectUrl.begin());
  t->pairingTries = 0;
  sendDevtools(t, json::write(json::object({{"id", callId(CallFrameTree, gen)}, {"method", "Page.getFrameTree"}})));
}
static void onFrameTree(Target* t, uint64_t gen, const Value& v) {
  auto want = t->expectUrl.find(gen);
  if (want == t->expectUrl.end()) return;
  if (gen && gen != t->pendingGen) return;  // superseded: its document is never shown
  const Value* tree = v.get("frameTree");
  const Value* frame = tree && tree->isObject() ? tree->get("frame") : nullptr;
  std::string loader = frame && frame->isObject() ? frame->str("loaderId") : std::string();
  std::string url = frame && frame->isObject() ? frame->str("url") : std::string();
  // The commit's own document: its URL at commit (frame tree now, or frameNavigated), or a
  // document of the same origin that has changed its own address since (replaceState in
  // its head): the frame tree shows the current address, not the committed one.
  std::string expected = withoutFragment(want->second);
  auto atCommit = t->navigatedUrl.find(loader);
  std::string origin = originOf(expected);
  bool urlMatches = !loader.empty() &&
                    (url == expected || (atCommit != t->navigatedUrl.end() && atCommit->second == expected) ||
                     (contains(t->renamedLoaders, loader) && origin != "null" && originOf(url) == origin));
  auto bound = t->genOf.find(loader);
  // A loader already bound may move only from a generation that was never shown and is no
  // longer pending (two commits of one URL racing); never from a document that was on screen.
  bool free = bound == t->genOf.end() || bound->second == gen ||
              (bound->second > t->shownGen && bound->second != t->pendingGen && gen != 0);
  if (urlMatches && free) { bindLoader(t, gen, loader); return; }
  if (++t->pairingTries > 20) {  // ~1 s: stays covered (fails closed)
    fprintf(stderr, "AXIO_CEF2 pairing_failed target %llu gen %llu url_matches %d\n", (unsigned long long)t->id,
            (unsigned long long)gen, int(urlMatches));
    testNote(t->id, "pairing_failed", json::object({{"gen", gen}, {"url_matches", urlMatches}}), EventClass::Critical);
    return;
  }
  cef::postUI([id = t->id, gen] {
    auto it = targets.find(id);
    if (it == targets.end()) return;
    sendDevtools(it->second, json::write(json::object({{"id", callId(CallFrameTree, gen)}, {"method", "Page.getFrameTree"}})));
  }, 50);
}
// Replies to the first-frame probe, in order: isolated world, frame callbacks, frame tree.
static void onProbeReply(Target* t, DevtoolsCall kind, uint64_t gen, bool ok, const Value& v) {
  if (!ok || gen != t->pendingGen || t->painted || t->probeGen != gen) return;
  if (kind == CallWorld) {
    const Value* context = v.get("executionContextId");
    if (!context || !context->isNumber()) return;
    static const char* const Chain =
        "new Promise(r=>requestAnimationFrame(()=>requestAnimationFrame(()=>requestAnimationFrame(()=>r(1)))))";
    Value params = json::object({{"expression", Chain}, {"contextId", context->number}, {"awaitPromise", true},
                                 {"returnByValue", true}});
    sendDevtools(t, json::write(json::object({{"id", callId(CallRaf, gen)}, {"method", "Runtime.evaluate"}, {"params", params}})));
  } else if (kind == CallRaf) {
    const Value* result = v.get("result");
    const Value* value = result && result->isObject() ? result->get("value") : nullptr;
    if (v.has("exceptionDetails") || !value || !value->isNumber() || value->number != 1) return;
    sendDevtools(t, json::write(json::object({{"id", callId(CallVerify, gen)}, {"method", "Page.getFrameTree"}})));
  } else if (kind == CallVerify) {
    const Value* tree = v.get("frameTree");
    const Value* frame = tree && tree->isObject() ? tree->get("frame") : nullptr;
    // Documents only move forward: the loader still current now was current while the
    // callbacks ran.
    if (!frame || !frame->isObject() || frame->str("loaderId") != t->pendingLoader) return;
    t->probeOkGen = gen;
    checkPainted(t);
  }
}
// DevTools Page events for one frame. `name`: a lifecycle event name, or "<navigated>" for
// Page.frameNavigated. Every event of the main frame names its document's loader.
static void lifecycle(Target* t, const std::string& frame, const std::string& loader, const std::string& name) {
  if (t->mainFrame.empty()) {  // Page.getFrameTree has not answered yet
    t->early.push_back({frame, loader, name});
    while (t->early.size() > 64) t->early.pop_front();
    return;
  }
  if (frame != t->mainFrame || loader.empty()) return;
  bool commitEvent = name == "init" || name == "commit" || name == "<navigated>";
  if (commitEvent) t->currentLoader = loader;
  if (commitEvent && !t->genOf.count(loader) && !contains(t->unbound, loader)) {
    t->unbound.push_back(loader);
    while (t->unbound.size() > 8) t->unbound.pop_front();
  }
  if (name == "firstPaint" || name == "firstContentfulPaint") {
    remember(t->paintedLoaders, loader, 32);
    checkPainted(t);
  } else if (name == "DOMContentLoaded" || name == "load") {
    // Parsed: from here a document that has not painted is one that paints nothing of its
    // own yet (empty, only frames, waiting for a subresource). Never waits for `load`,
    // which waits for every frame and image.
    remember(t->readyLoaders, loader, 32);
    maybeProbe(t);
  }
}
// Page.frameNavigated of the main frame: the URL its document committed with.
static void navigated(Target* t, const std::string& frame, const std::string& loader, const std::string& url) {
  if (t->mainFrame.empty() || frame != t->mainFrame || loader.empty()) return;
  if (!t->navigatedUrl.count(loader)) {
    t->navigatedOrder.push_back(loader);
    while (t->navigatedOrder.size() > 16) { t->navigatedUrl.erase(t->navigatedOrder.front()); t->navigatedOrder.pop_front(); }
  }
  t->navigatedUrl[loader] = url;
}
// Page.navigatedWithinDocument of the main frame (fragment, pushState, replaceState): the
// current document changed its own address. An address change is always same-origin.
static void renamed(Target* t, const std::string& frame) {
  if (t->mainFrame.empty() || frame != t->mainFrame || t->currentLoader.empty()) return;
  remember(t->renamedLoaders, t->currentLoader, 16);
}
static bool framesHeld(Target* t) { return !t->unbound.empty(); }

static void resetDocumentState(Target* t) {
  t->popups = 0;
  t->popupReq = 0;  // a commit closes the old document's requests (the shell's too)
  t->progress = 0;
  t->editable = t->password = t->composing = false;
  t->inputMode = CEF_TEXT_INPUT_MODE_DEFAULT;
  t->caret = {};
  t->textDirty = true;
  t->cursor = 1;
  t->cursorDirty = true;
  if (t->popupShown) {
    t->popupShown = false;
    if (agreed & CapPopupSurfaces) plat::surfaceSend(surfaceHideMsg(t->id));
  }
  if (t->a11y) t->mirror.reset();
  scheduleLatest();
}

// Whether the committed document came over a secure connection with nothing insecure in it:
// https, a secure connection, and only secure content so far (CEF's SSL status of the
// visible navigation entry). Never true for an error document.
static bool secureNow(Target* t, const std::string& url, int error) {
  if (error || schemeOf(url) != "https") return false;
  bool secure = false;
  WITH_HOST(t, h) {
    cef_navigation_entry_t* entry = h->get_visible_navigation_entry(h);
    cef::Held heldEntry{entry ? &entry->base : nullptr};
    cef_sslstatus_t* ssl = entry ? entry->get_sslstatus(entry) : nullptr;
    cef::Held heldSsl{ssl ? &ssl->base : nullptr};
    secure = ssl && ssl->is_secure_connection(ssl) && ssl->get_content_status(ssl) == SSL_CONTENT_NORMAL_CONTENT;
  }
  return secure;
}
static void reportZoom(Target* t) {
  auto* h = hostOf(t);
  AXIO_HOLD(h);
  if (!h || !t->committedGen) return;
  // CEF reports Chromium's logarithmic zoom level, including changes made
  // from another tab on this host. Never infer the result from a key count.
  const double factor = std::pow(1.2, h->get_zoom_level(h));
  if (!std::isfinite(factor) || factor < 0.249 || factor > 5.001) return;
  const int percent = int(std::lround(100 * factor));
  if (t->zoomGen == t->committedGen && t->zoomPercent == percent) return;
  t->zoomGen = t->committedGen;
  t->zoomPercent = percent;
  emit(t->id, EventClass::Latest, "zoom_state", json::object({{"gen", t->committedGen}, {"percent", percent}}));
}

// `security` of the committed document when it changed (latest-state; a loss of security
// is applied by the shell at once, §7.4 rule 5).
static void reportSecurity(Target* t) {
  if (t->committedGen < 2) return;
  bool secure = secureNow(t, t->committedUrl, t->committedError);
  if (secure == t->secure) return;
  t->secure = secure;
  emit(t->id, EventClass::Latest, "security", json::object({{"gen", t->committedGen}, {"secure_content", secure}}));
}

// A main-frame cross-document commit. `error`: a net error code when the document is
// Chromium's error page for `url` (CEF reports those with OnLoadError and no OnLoadStart);
// it is a document of its own, with an opaque origin, never the previous one's.
static void reportLife(Target* t, const char* refused = nullptr);
static void navEnd(Target* t, const Target::Nav& n, bool cancelled, const char* reason = nullptr);
static Target::Nav* navByCommand(Target* t, uint64_t command) {
  for (auto& n : t->navs)
    if (n.command == command) return &n;
  return nullptr;
}
// Whether a commit's transition is one only `Page.navigate` makes: typed, or Chromium's
// reload of a typed address (from the address bar). A page's navigation is a link, a form, a
// reload or a client redirect, and history is marked forward/back: never this.
static bool shellTransition(int transition) {
  if (transition & (TT_FORWARD_BACK_FLAG | TT_CLIENT_REDIRECT_FLAG)) return false;
  int core = transition & TT_SOURCE_MASK;
  return core == TT_EXPLICIT || (core == TT_RELOAD && (transition & TT_DIRECT_LOAD_FLAG));
}
static bool reloadTransition(int transition) {
  return !(transition & (TT_FORWARD_BACK_FLAG | TT_CLIENT_REDIRECT_FLAG)) && (transition & TT_SOURCE_MASK) == TT_RELOAD;
}
// The record whose document this main-frame commit is, removed from `navs` (none: the
// page's). By Chromium's identity first: the loader of the document the main frame now holds
// (DevTools commit events, when they came before CEF's), against each record's loader.
// Otherwise by what only that record makes: a typed commit is the oldest record Chromium
// answered as ready (one per frame, committed in that order), a reload commit the oldest
// reload Chromium started, an error document the oldest one answered with a net error.
// Records Chromium made ready before the one taken and that did not commit ended: Chromium
// commits a frame's navigations in the order they became ready.
static Target::Nav takeCommitted(Target* t, int transition, int error, std::vector<Target::Nav>& overtaken, std::string& by) {
  Target::Nav none;
  int pick = -1;
  for (size_t i = 0; i < t->navs.size() && !t->currentLoader.empty(); ++i)
    if (t->navs[i].ready && t->navs[i].loader == t->currentLoader) { pick = int(i); by = "loader"; break; }
  for (size_t i = 0; i < t->navs.size() && pick < 0; ++i) {
    const Target::Nav& n = t->navs[i];
    if (!n.ready) continue;
    bool fits = n.reload ? (error ? true : reloadTransition(transition))
                         : (error ? n.readyError : (!n.readyError && shellTransition(transition)));
    if (fits) { pick = int(i); by = n.reload ? "reload" : "transition"; }
  }
  if (pick < 0) return none;
  Target::Nav mine = t->navs[size_t(pick)];
  std::deque<Target::Nav> rest;
  for (size_t i = 0; i < t->navs.size(); ++i) {
    if (int(i) == pick) continue;
    if (int(i) < pick && t->navs[i].ready) overtaken.push_back(t->navs[i]);
    else rest.push_back(t->navs[i]);
  }
  t->navs.swap(rest);
  return mine;
}
static void onCommit(Target* t, const std::string& url, int transition, int error = 0) {
  // The blank page of a restore is never reported: the tab keeps its panel (§15.5).
  if (!error && t->restore == Target::Restore::Blank && url == "about:blank") { requestPairing(t, 0, url); return; }
  // Whose document (I3): the shell navigation Chromium answered as ready to commit, when
  // this commit is one only a shell navigation makes (an error document: the one Chromium
  // answered with a net error). Chromium commits one main-frame navigation at a time, in the
  // order they became ready, so it is the oldest ready one. Anything else is the page's.
  Target::Nav mine;
  std::vector<Target::Nav> overtaken;
  std::string pairedBy;
  if (t->restore != Target::Restore::Replacing) mine = takeCommitted(t, transition, error, overtaken, pairedBy);
  // Test builds: a document of a record already ended as cancelled must never commit.
  if (!t->currentLoader.empty() && contains(t->endedLoaders, t->currentLoader))
    testNote(t->id, "commit_after_cancel", json::object({{"loader", t->currentLoader}, {"url", url}}), EventClass::Critical);
  uint64_t gen = ++t->committedGen;
  t->pendingGen = gen;
  t->painted = false;
  t->pendingLoader.clear();
  t->skip = init.firstPaintSkip;
  t->committedUrl = url;
  t->currentUrl = url;
  t->committedOrigin = error ? "null" : originOf(url);
  t->committedError = error;
  std::string cause = "page";
  uint64_t nav = 0, command = 0;
  if (t->restore == Target::Restore::Replacing) {
    cause = "restore";
    nav = t->restoreNav;
    t->restoreNav = 0;
    t->restore = Target::Restore::None;
    if (t->restoreCommand) { completed(t->restoreCommand, true); t->restoreCommand = 0; }
  } else if (mine.command) {
    nav = mine.nav;
    command = mine.command;
    cause = mine.cause;
  }
  requestPairing(t, gen, error ? std::string(ErrorDocumentUrl) : url);
  resetDocumentState(t);
  // The new document has the focus the shell gave the view. Chromium focuses the page after a
  // browser-UI load (LoadURL) but not after a DevTools Page.navigate, and Blink drops IME
  // composition for an unfocused widget (key events still reach the focused field).
  if (t->hasConfig && (t->config.flags & ConfigFocused)) {
    WITH_HOST(t, h) h->set_focus(h, 1);
  }
  t->secure = secureNow(t, url, error);
  Value fields = json::object({{"gen", gen}, {"nav", nav}, {"url", url}, {"secure_content", t->secure}});
  if (error) fields["error"] = error;
  critical(t->id, "commit", std::move(fields));
  // Test builds: what the commit was, beyond the schema (the suites check the restore route's
  // cause, transition and gesture, §15.5).
  testNote(t->id, "commit_detail",
           json::object({{"gen", gen},
                         {"url", url},
                         {"origin", t->committedOrigin},
                         {"cause", cause},
                         {"transition", transition & 0xff},
                         {"transition_flags", unsigned(transition) & 0xffffff00u},
                         {"user_gesture", t->lastGesture},
                         {"redirect", t->lastRedirect},
                         {"loader", mine.loader},
                         {"current_loader", t->currentLoader},
                         {"paired_by", pairedBy}}),
           EventClass::Critical);
  // A certificate error's document: the shell's certificate-error UI (TLS) over it.
  if (error <= -200 && error > -300)
    critical(t->id, "nav_fail", json::object({{"gen", gen}, {"nav", 0}, {"url", url}, {"certificate", true}, {"cancelled", false}}));
  // An error document is the navigation carried out (its commit names the error).
  if (command) completed(command, true);
  for (auto& o : overtaken) navEnd(t, o, true);
  // The old document's players, sockets and hook reports were dropped at Page.frameNavigated,
  // in order with the page's own events (lifeNavigated); frames in other processes detach.
  reportLife(t);
}

// ---- Restore route (§15.5) -----------------------------------------------------------------
// A restore that failed: its command is answered `ok: false` with the reason (the shell keeps
// the tab's panel, §15.5).
static void restoreFail(Target* t, const std::string& reason) {
  t->restore = Target::Restore::None;
  completed(t->restoreCommand, false, reason);
  t->restoreCommand = 0;
  t->restoreNav = 0;
  testNote(t->id, "restore_failed", json::object({{"reason", reason}, {"url", t->restoreUrl}}), EventClass::Critical);
}
static void startRestore(Target* t, const std::string& url, uint64_t command, uint64_t nav) {
  std::string scheme = schemeOf(url);
  // Only addresses an opaque page may navigate to, and only http(s): file:, data:,
  // view-source:, javascript: and every other scheme keep the panel.
  if (scheme != "http" && scheme != "https") {
    completed(command, false, "restore_unsupported");
    return;
  }
  t->restore = Target::Restore::Blank;
  t->restoreUrl = url;
  t->restoreCommand = command;
  t->restoreNav = nav;
  uint64_t epoch = ++t->restoreEpoch;
  cef_frame_t* frame = t->browser->get_main_frame(t->browser);
  cef::Held held{frame ? &frame->base : nullptr};
  if (!frame) { restoreFail(t, "no_frame"); return; }
  std::u16string blank = u"about:blank";
  cef_string_t s = view(blank);
  frame->load_url(frame, &s);
  cef::postUI([id = t->id, epoch] {
    auto it = targets.find(id);
    if (it == targets.end() || it->second->restoreEpoch != epoch || it->second->restore == Target::Restore::None) return;
    restoreFail(it->second, "restore_timeout");
  }, 10000);
}
static void askOrigin(Target* t) {
  cef_frame_t* frame = t->browser->get_main_frame(t->browser);
  cef::Held held{frame ? &frame->base : nullptr};
  if (!frame) { restoreFail(t, "no_frame"); return; }
  std::u16string name = u"axio.origin?";
  cef_string_t n = view(name);
  cef_process_message_t* message = cef::p_cef_process_message_create(&n);
  cef_list_value_t* args = message->get_argument_list(message);
  args->set_int(args, 0, int(t->restoreEpoch & 0x7fffffff));
  args->base.release(&args->base);
  frame->send_process_message(frame, PID_RENDERER, message);
}
static void onBlankOrigin(Target* t, int epoch, const std::string& origin) {
  if (t->restore != Target::Restore::Blank || epoch != int(t->restoreEpoch & 0x7fffffff)) return;
  if (origin != "null") { restoreFail(t, "blank_not_opaque"); return; }
  cef_frame_t* frame = t->browser->get_main_frame(t->browser);
  cef::Held held{frame ? &frame->base : nullptr};
  if (!frame) { restoreFail(t, "no_frame"); return; }
  std::string script = "(function(){if(self.origin!==\"null\")return;location.replace(" + jsStringLiteral(t->restoreUrl) + ");})();";
  std::u16string code = json::toUtf16(script), scriptUrl = u"about:blank";
  cef_string_t c = view(code), u = view(scriptUrl);
  t->restore = Target::Restore::Replacing;
  frame->execute_java_script(frame, &c, &u, 0);
}

// ---- Navigation commands ------------------------------------------------------------------
// The target closes or the host quits: every shell command still open is answered (no
// event: the target's events end with it).
static void endAllNavs(Target* t) {
  for (auto& n : t->navs)
    if (n.command) completed(n.command, true);
  t->navs.clear();
  if (t->restoreCommand) restoreFail(t, "superseded");
}
// A navigation record that ended without a document of its own: `nav_fail {cancelled}` with
// its own address (superseded, aborted, a download or a 204; a shell navigation that stayed
// in the committed document), and its command answered.
static void navEnd(Target* t, const Target::Nav& n, bool cancelled, const char* reason) {
  Value fields = json::object({{"gen", t->committedGen}, {"nav", n.nav}, {"url", n.url},
                               {"certificate", false}, {"cancelled", cancelled}});
  if (reason) fields["reason"] = std::string(reason);
  critical(t->id, "nav_fail", std::move(fields));
  if (!n.loader.empty()) remember(t->endedLoaders, n.loader, 32);
  if (n.command) completed(n.command, true);
}
static void navRemove(Target* t, const Target::Nav* n) {
  t->navs.erase(t->navs.begin() + (n - &t->navs[0]));
}
static constexpr size_t NavsMax = 32;
static int64_t lifeNowMs();
static void lifeCall(Target* t, const std::string& session, const std::string& method, Value params,
                     std::function<void(bool, const Value&)> done);
// Whose navigation (I3, §15.4, §16). Chromium answers each `Page.navigate` exactly once, with
// its own identity for the navigation it started:
//  - when that navigation is about to commit (its request handed to the document's host):
//    `loaderId` (and `errorText` for an error document). The record is ready: Chromium's
//    next main-frame commit of a typed transition (onCommit) is its document;
//  - when the navigation ended without a document (replaced by another one, stopped, a
//    `beforeunload` that kept the page, a download, a 204): `errorText` net::ERR_ABORTED;
//  - when Chromium started nothing (the same document, a fragment, nothing to do): no loader.
// The last two end the record at once in its own `nav_fail {cancelled}` with its own address.
static void navAnswered(uint64_t target, uint64_t command, bool ok, const Value& r) {
  auto it = targets.find(target);
  if (it == targets.end()) return;
  Target* t = it->second;
  Target::Nav* n = navByCommand(t, command);
  if (!n || n->ready) return;  // ended meanwhile (closed, quit)
  std::string loader = r.str("loaderId"), error = r.str("errorText");
  testNote(t->id, "nav_answer", json::object({{"nav", n->nav}, {"ok", ok}, {"loader", loader}, {"error", error}}));
  if (!ok) {  // Chromium refused the address
    navRemove(t, n);
    completed(command, false, "bad_url");
    return;
  }
  if (loader.empty() || error == "net::ERR_ABORTED") {
    Target::Nav done = *n;
    navRemove(t, n);
    if (!loader.empty()) {
      t->shellAborts.push_back({done.url, lifeNowMs()});
      while (t->shellAborts.size() > 8) t->shellAborts.pop_front();
    }
    navEnd(t, done, true);
    return;
  }
  n->ready = true;
  n->readyError = !error.empty();
  n->loader = loader;
  // A shell navigation older than this one that Chromium has not answered has no request
  // left (one per frame): it ended.
  std::deque<Target::Nav> ended;
  for (auto i = t->navs.begin(); i != t->navs.end();) {
    if (i->command == command) break;
    if (!i->ready) { ended.push_back(*i); i = t->navs.erase(i); } else ++i;
  }
  for (auto& e : ended) navEnd(t, e, true);
  // No clock ends a ready record: Chromium knows nothing of one. It ends with its document's
  // commit, a commit that overtook it, its renderer's end, or the target's close.
}
static void issue(Target* t, const std::string& url, const std::string& cause, uint64_t command, uint64_t nav) {
  if (t->navs.size() >= NavsMax) {  // bounded: the oldest ends as cancelled
    Target::Nav old = t->navs.front();
    t->navs.pop_front();
    navEnd(t, old, true);
  }
  Target::Nav n;
  n.nav = nav;
  n.command = command;
  n.cause = cause;
  n.url = url;
  t->navs.push_back(n);
  lifeCall(t, "", "Page.navigate", json::object({{"url", url}, {"transitionType", "typed"}}),
           [id = t->id, command](bool ok, const Value& r) { navAnswered(id, command, ok, r); });
}
static void navigate(Target* t, const std::string& url, const std::string& cause, uint64_t command, uint64_t nav) {
  if (t->restoreCommand) restoreFail(t, "superseded");
  if (cause == "restore") { startRestore(t, url, command, nav); return; }
  t->restore = Target::Restore::None;
  issue(t, url, cause, command, nav);
}
// A reload is Chromium's own reload of the entry shown (`reload()`, every address: a
// fragment, a page-set hash and a pushed address reload the document). Its identity is the
// loader Chromium names when it starts that navigation (Page.frameStartedNavigating, type
// reload; `startedNavigating`), within the call. An entry that holds a form's POST is never
// reloaded (§21.8): the form is never sent again and the document and its history entry stay;
// the command ends in `nav_fail {cancelled, reason: resubmit_required}` (a shell UI to confirm
// a resubmit is open). Chromium is never asked, so its repost question never comes.
static Target* reloading = nullptr;  // the target whose reload() is running
static bool reloadStarted = false;   // ... and Chromium named its navigation within the call
static void reloadTarget(Target* t, const std::string& cause, uint64_t command, uint64_t nav) {
  if (t->restoreCommand) restoreFail(t, "superseded");
  std::string url;
  bool post = false;
  WITH_HOST(t, h) {
    cef_navigation_entry_t* entry = h->get_visible_navigation_entry(h);
    cef::Held held{entry ? &entry->base : nullptr};
    if (entry) { url = cef::take(entry->get_url(entry)); post = entry->has_post_data(entry) != 0; }
  }
  if (url.empty()) url = t->currentUrl.empty() ? t->committedUrl : t->currentUrl;
  if (url.empty() || url.size() > MaxUrl) { completed(command, false, "nothing_to_reload"); return; }
  t->restore = Target::Restore::None;
  Target::Nav n;
  n.nav = nav;
  n.command = command;
  n.cause = cause;
  n.url = url;
  n.reload = true;
  if (post) {
    testNote(t->id, "reload_refused", json::object({{"nav", nav}, {"reason", "resubmit_required"}}));
    navEnd(t, n, true, "resubmit_required");
    return;
  }
  if (t->navs.size() >= NavsMax) {  // bounded: the oldest ends as cancelled
    Target::Nav old = t->navs.front();
    t->navs.pop_front();
    navEnd(t, old, true);
  }
  // Chromium ignores a reload while its reload of that entry is under way: the newest
  // command wins, so the older one is stopped first (it ends `cancelled`, below).
  bool reloadUnderWay = std::any_of(t->navs.begin(), t->navs.end(), [](const Target::Nav& o) { return o.reload && o.ready; });
  t->navs.push_back(n);
  if (reloadUnderWay) t->browser->stop_load(t->browser);
  reloading = t;
  reloadStarted = false;
  t->browser->reload(t->browser);
  reloading = nullptr;
  testNote(t->id, "reload_issued", json::object({{"nav", nav}, {"started_in_call", reloadStarted}}));
  if (!reloadStarted) {
    // Chromium names a reload it starts within the call (it starts it there, a page's
    // `beforeunload` too). None named: it started nothing (a reload of that entry already
    // under way, or no entry), and the command ends at once, as one Chromium answers without
    // a loader.
    for (auto i = t->navs.begin(); i != t->navs.end(); ++i)
      if (i->command == command && !i->ready) { Target::Nav done = *i; t->navs.erase(i); navEnd(t, done, true); break; }
  }
}
// Page.frameStartedNavigating of the main frame: Chromium names a navigation it starts. A
// reload started within the shell's reload() call is that command's.
static void startedNavigating(Target* t, const std::string& frame, const std::string& loader, const std::string& type) {
  if (loader.empty() || (!t->mainFrame.empty() && frame != t->mainFrame)) return;
  if (type != "reload" && type != "reloadBypassingCache") return;
  for (auto& n : t->navs) {
    if (!n.reload || n.ready) continue;
    n.ready = true;
    n.loader = loader;
    if (reloading == t) reloadStarted = true;
    testNote(t->id, "reload_started", json::object({{"nav", n.nav}, {"loader", loader}, {"in_call", reloading == t}}));
    return;
  }
}

// An address over the limit (§7.4 rule 7): the schema turns an address over 8,192 characters
// into `tab_fault {url_too_long}`, which ends only this tab. The host sends it cut to 8,193.
static void urlTooLong(Target* t) {
  critical(t->id, "url", json::object({{"gen", t->committedGen}, {"url", std::string(MaxUrl + 1, 'x')}}));
}

// ---- CEF handlers -------------------------------------------------------------------------
// CEF owns the callback after download_image. Never retain a Target across
// the download. A closed browser or a newer document invalidates this result.
struct SiteIcon {
  cef_download_image_callback_t api{};
  std::atomic<int> refs{1};
  int browser;
  uint64_t generation;
  size_t index;
  SiteIcon(Target* t, size_t i) : browser(t->browserId), generation(t->committedGen), index(i) {
    api.base.size = sizeof(api);
    api.base.add_ref = [](cef_base_ref_counted_t* b) { reinterpret_cast<SiteIcon*>(b)->refs++; };
    api.base.release = [](cef_base_ref_counted_t* b) {
      auto* self = reinterpret_cast<SiteIcon*>(b);
      if (--self->refs == 0) { delete self; return 1; }
      return 0;
    };
    api.base.has_one_ref = [](cef_base_ref_counted_t* b) { return int(reinterpret_cast<SiteIcon*>(b)->refs == 1); };
    api.base.has_at_least_one_ref = [](cef_base_ref_counted_t* b) { return int(reinterpret_cast<SiteIcon*>(b)->refs > 0); };
    api.on_download_image_finished = [](cef_download_image_callback_t* cb, const cef_string_t*, int status, cef_image_t* image) {
      AXIO_HOLD(image);
      auto* self = reinterpret_cast<SiteIcon*>(cb);
      auto it = byBrowser.find(self->browser);
      if (!image || status != 200 || it == byBrowser.end() || it->second->committedGen != self->generation) return;
      int w = 0, h = 0;
      // Prefer a real high-density representation when present. CEF returns
      // the closest stored bitmap, not an upsampled 1x representation.
      auto* data = image->get_as_bitmap(image, 2, CEF_COLOR_TYPE_BGRA_8888, CEF_ALPHA_TYPE_POSTMULTIPLIED, &w, &h);
      AXIO_HOLD(data);
      // max_image_size is in DIP. The callback can contain a larger
      // physical representation even on a 1x window.
      fprintf(stderr, "axio-cr icon pixels=%dx%d at=%lld\n", w, h, (long long)lifeNowMs());
      if (!data || w < 1 || h < 1 || w > 256 || h > 256) return;
      std::vector<uint8_t> pixels(size_t(w * h * 4));
      if (data->get_data(data, pixels.data(), pixels.size(), 0) != pixels.size()) return;
      constexpr char hex[] = "0123456789abcdef";
      std::string raster;
      // Fit the padded source square into at most 68 physical pixels.
      // Integer area weights include the transparent margins. Filter
      // premultiplied colours and convert back to straight BGRA for GPUI.
      const int extent = std::max(w, h);
      const int side = std::min(extent, 68);
      const int left = (extent - w) / 2, top = (extent - h) / 2;
      Target* target = it->second;
      if (target->closing || side < target->bestIconSide ||
          (side == target->bestIconSide && self->index >= target->bestIconIndex)) return;
      bool visible = false;
      raster.reserve(size_t(side * side * 8));
      auto append = [&](uint64_t c) {
        raster += hex[c >> 4];
        raster += hex[c & 15];
      };
      for (int y = 0; y < side; ++y) for (int x = 0; x < side; ++x) {
        const int x0 = x * extent, y0 = y * extent;
        const int x1 = x0 + extent, y1 = y0 + extent;
        uint64_t alpha = 0, rgb[3] = {};
        for (int j = std::max(top, y0 / side); j < top + h && j * side < y1; ++j) {
          const int dy = std::min(y1, (j+1)*side) - std::max(y0, j*side);
          for (int i = std::max(left, x0 / side); i < left + w && i * side < x1; ++i) {
            const int dx = std::min(x1, (i+1)*side) - std::max(x0, i*side);
            const auto* p = pixels.data() + ((j-top) * w + i-left) * 4;
            const uint64_t weight = dx * dy * p[3];
            alpha += weight;
            for (int c = 0; c < 3; ++c) rgb[c] += weight * p[c];
          }
        }
        for (auto sum : rgb) append(alpha ? (sum + alpha / 2) / alpha : 0);
        auto opacity = (alpha + extent * extent / 2) / (extent * extent);
        visible |= opacity != 0;
        append(opacity);
      }
      if (!visible) return;
      target->bestIconSide = side;
      target->bestIconIndex = self->index;
      emit(target->id, EventClass::Latest, "favicon", json::object({{"gen", self->generation}, {"bgra", raster}}));
    };
  }
};

static Ref<cef_app_t> app;
static Ref<cef_browser_process_handler_t> processHandler;
static Ref<cef_client_t> client;
static Ref<cef_life_span_handler_t> lifespan;
static Ref<cef_render_handler_t> render;
static Ref<cef_display_handler_t> display;
static Ref<cef_load_handler_t> loading;
static Ref<cef_request_handler_t> request;
static Ref<cef_keyboard_handler_t> keyboard;
static Ref<cef_permission_handler_t> permissions;
static Ref<cef_jsdialog_handler_t> jsDialogs;
static Ref<cef_dialog_handler_t> dialogs;
static Ref<cef_download_handler_t> downloads;
static Ref<cef_context_menu_handler_t> contextMenu;
static Ref<cef_accessibility_handler_t> accessibility;  // one per process; routes by the focused tab
static Ref<cef_dev_tools_message_observer_t> devtools;
static Ref<cef_frame_handler_t> frames;
static cef_browser_t* accessibilityBrowser = nullptr;  // set while a handler call is dispatched

static void sendDevtools(Target* t, const std::string& message) {
  WITH_HOST(t, h) h->send_dev_tools_message(h, message.data(), message.size());
}

// ---- Lifecycle (contract §21.9) ----------------------------------------------------------
// The shell decides when a hidden target is frozen (`freeze`); this host freezes with
// Chromium's own mechanism, the page lifecycle state `frozen` (WebContents::SetPageFrozen,
// through the in-process DevTools protocol's Page.setWebLifecycleState): the page gets
// `freeze`, its timers, tasks, dedicated workers and loaders stop; the document stays. It
// runs again (`active`, the page gets `resume`) before it is shown, and before a command
// acts on it.
//
// What keeps a target awake (fix round 3, recheck 2):
//  - audio: a media element playing (DevTools `Media`: play/pause/ended per player) or a
//    running realtime AudioContext (`WebAudio`), in the page and every frame of another
//    process (`Target.setAutoAttach`, flattened, no cap). Only playing players and running
//    contexts are kept; past LifeTrackMax the target counts as audible until its main frame
//    navigates. Playing, not audible: CEF has no audibility signal for a client;
//  - capture: camera, microphone or screen (OnMediaAccessChange);
//  - connection: from the renderer's hook in every document of every frame (renderer.cc,
//    LifeHook: WebSockets, EventSources, peer connections), and in workers from `Network`
//    events of their own sessions (`webSocketCreated/Closed`, an EventSource request until it
//    ends) plus a count of the sockets a worker opened before its session was set up (it runs
//    while it is attached). `Network` is enabled in worker sessions only: in a page or frame
//    it makes the renderer report every WebSocket frame and request (recheck 2, finding 2).
//    A connection that ended while hidden holds for LingerMs more (a page that reconnects;
//    finding 5);
//  - worker: a running SharedWorker of an origin this target has a document of (DevTools
//    target discovery, `Target.targetCreated/Destroyed`: a worker that closes itself ends it;
//    one of an opaque origin, a data: URL, holds every target; recheck 2, findings 1 and 7),
//    or a running service worker that controls the page (`ServiceWorker` domain);
//  - shared_state: another target of this host waits for a Web Lock or an IndexedDB open of
//    an origin this target has a document of; a frozen holder would never let go (finding 3).
//    A frozen target of that origin is thawed;
//  - loading: a load in progress (bounded by the shell). A load younger than LoadFreshMs
//    refuses a freeze.
// A freeze asks every frame's current document for its hook's state ("axio.life?"): the
// answer is the proof that the hook runs there (finding 1). A frame that says it is not
// hooked, or no answer within LifeAskMs, refuses `unsupported`. A mandatory reason that
// appears on a frozen target (its push, a worker's socket, a waiter of its origin) thaws it,
// reported (finding 4).
constexpr int DevtoolsFreeze = 4, DevtoolsActive = 5;  // ids below 2^24: replies are ignored
constexpr int DevtoolsMedia = 6, DevtoolsWebAudio = 7, DevtoolsAttach = 8, DevtoolsServiceWorker = 9, DevtoolsDiscover = 10;
constexpr int LifeCallBase = 0x40000000;  // continuation ids (lifeCall)
constexpr size_t LifeTrackMax = 4096;     // per set; past it the target fails closed (awake)
constexpr size_t LifeFramesMax = 1024;    // frames with a hook report kept per target
constexpr int64_t LoadFreshMs = 1000, LingerMs = 30000, LifeAskMs = 2500, SubNavMs = 5000;

static std::map<int, std::pair<uint64_t, std::function<void(bool, const Value&)>>> lifeCalls;
static int nextLifeCall = 0;
static void lifeCall(Target* t, const std::string& session, const std::string& method, Value params,
                     std::function<void(bool, const Value&)> done) {
  int id = LifeCallBase + (nextLifeCall++ & 0x3fffffff);
  lifeCalls[id] = {t->id, std::move(done)};
  Value m = json::object({{"id", id}, {"method", method}, {"params", std::move(params)}});
  if (!session.empty()) m["sessionId"] = session;
  sendDevtools(t, json::write(m));
}
// Answers a continuation; false when `id` is not one.
static bool lifeAnswer(int id, bool ok, const Value& result) {
  auto it = lifeCalls.find(id);
  if (it == lifeCalls.end()) return false;
  auto [target, done] = std::move(it->second);
  lifeCalls.erase(it);
  if (targets.count(target)) done(ok, result);
  return true;
}

static int64_t lifeNowMs() { return int64_t(plat::nowNs() / 1000000); }
static bool lifeAudio(Target* t) { return !t->playing.empty() || !t->audioContexts.empty() || t->audioOverflow; }
// Open now (no linger).
static bool lifeConnectedNow(Target* t) {
  if (!t->sockets.empty() || !t->eventSources.empty() || t->trackOverflow) return true;
  for (auto& [k, f] : t->frameLife) if (f.conn > 0) return true;
  return false;
}
// Open now, or ended while hidden less than LingerMs ago; notes the end. One that ended while
// shown does not linger.
static bool lifeConnected(Target* t) {
  bool now = lifeConnectedNow(t);
  if (now) t->connWas = true;
  else if (t->connWas) { t->connWas = false; t->connEndMs = t->hidden ? lifeNowMs() : 0; }
  return now || (t->connEndMs && lifeNowMs() - t->connEndMs < LingerMs);
}
static bool lifeSharedWorker(Target* t) {
  for (auto& [id, origin] : t->sharedWorkers) {
    if (origin == "*") return true;
    for (auto& [k, f] : t->frameLife) if (f.origin == origin) return true;
  }
  return false;
}
// The origin a shared worker's script URL runs in; "*" when it cannot be told (data:, opaque).
static std::string workerOrigin(const std::string& url) {
  std::string u = url.rfind("blob:", 0) == 0 ? url.substr(5) : url;
  std::string o = originOf(u);
  return o == "null" ? "*" : o;
}
static bool lifeWorker(Target* t) { return lifeSharedWorker(t) || !t->serviceWorkers.empty(); }
// Another target waits for a lock or database of an origin this one has a document of.
static bool lifeSharedState(Target* t) {
  for (auto& [k, f] : t->frameLife) {
    if (f.origin.empty() || f.origin == "null") continue;
    for (auto& [id, u] : targets) {
      if (u == t) continue;
      for (auto& [k2, w] : u->frameLife) if (w.waits > 0 && w.origin == f.origin) return true;
    }
  }
  return false;
}
// A frame's navigation that has not committed yet (the first SubNavMs): its new document may
// open a connection the moment it runs (recheck 2, the frame added in the grace). Past that
// it is a slow or hung load, bound like the page's own.
static bool lifeFrameNavigating(Target* t) {
  int64_t now = lifeNowMs();
  for (auto& [f, since] : t->frameNavs) if (now - since < SubNavMs) return true;
  return false;
}
static bool lifeLoading(Target* t) {
  bool navigating = !t->navs.empty();  // a shell command not ended
  return t->loading || navigating || t->restore != Target::Restore::None || lifeFrameNavigating(t);
}
static bool lifeFreezable(Target* t) {
  return t->mediaOk && t->webAudioOk && t->attachOk && t->serviceWorkerOk && t->discoverOk;
}
static std::vector<std::string> lifeReasons(Target* t) {
  std::vector<std::string> r;
  if (lifeAudio(t)) r.push_back("audio");
  if (t->capture) r.push_back("capture");
  if (lifeConnected(t)) r.push_back("connection");
  if (lifeLoading(t)) r.push_back("loading");
  if (lifeWorker(t)) r.push_back("worker");
  if (lifeSharedState(t)) r.push_back("shared_state");
  return r;
}
static void reportLife(Target* t, const char* refused) {
  if (!t->browser || t->committedGen < 2) return;  // nothing committed yet: reported at the commit
  std::vector<Value> awake;
  for (auto& r : lifeReasons(t)) awake.push_back(Value(r));
  const char* state = t->frozen ? "frozen" : t->hidden ? "background" : "running";
  Value v = json::object({{"gen", t->committedGen}, {"state", state}, {"awake", t->frozen ? json::array() : json::array(awake)},
                          {"freezable", lifeFreezable(t)}});
  if (refused) v["refused"] = refused;
  std::string line = json::write(v);
  if (!refused && line == t->lastLife) return;
  t->lastLife = line;
  emit(t->id, EventClass::Latest, "lifecycle", std::move(v));
}

static void setFrozen(Target* t, bool frozen) {
  if (t->frozen == frozen || !t->browser) return;
  t->frozen = frozen;
  (frozen ? t->freezes : t->thaws) += 1;
  sendDevtools(t, std::string("{\"id\":") + std::to_string(frozen ? DevtoolsFreeze : DevtoolsActive) +
                      ",\"method\":\"Page.setWebLifecycleState\",\"params\":{\"state\":\"" + (frozen ? "frozen" : "active") +
                      "\"}}");
  if (TestHooks)
    testNote(t->id, "test_lifecycle",
         json::object({{"frozen", frozen}, {"freezes", double(t->freezes)}, {"thaws", double(t->thaws)}}));
}

// What refuses a freeze now (the linger included).
static bool lifeAwake(Target* t) {
  bool freshLoad = (lifeLoading(t) && lifeNowMs() - t->loadStartedMs < LoadFreshMs) || lifeFrameNavigating(t);
  bool connected = lifeConnected(t);
  return lifeAudio(t) || t->capture || connected || lifeWorker(t) || lifeSharedState(t) || freshLoad;
}
// A mandatory reason on a frozen target thaws it (a page's own report, a worker's socket, a
// waiter of its origin); a service worker's start does not (it may run for a push message).
static void lifeWake(Target* t) {
  if (!t->frozen) return;
  if (lifeAudio(t) || t->capture || lifeConnectedNow(t) || lifeSharedWorker(t) || lifeSharedState(t)) {
    setFrozen(t, false);
    if (TestHooks) testNote(t->id, "test_life_woke", json::emptyObject());
  }
}

static void lifeCountWorker(Target* t, const std::string& child);
static void lifeDecide(Target* t) {
  if (!t->hidden || t->closing) { reportLife(t, "not_hidden"); return; }
  if (t->frozen) { reportLife(t); return; }
  if (lifeAwake(t)) { reportLife(t, "awake"); return; }
  setFrozen(t, true);
  reportLife(t);
}

static std::vector<std::string> frameIds(Target* t) {
  std::vector<std::string> ids;
  cef_string_list_t list = cef::p_cef_string_list_alloc();
  t->browser->get_frame_identifiers(t->browser, list);
  size_t n = cef::p_cef_string_list_size(list);
  for (size_t i = 0; i < n; ++i) {
    cef_string_t s{};
    cef::p_cef_string_list_value(list, i, &s);
    ids.push_back(utf8(&s));
    if (s.dtor) s.dtor(s.str);
  }
  cef::p_cef_string_list_free(list);
  return ids;
}

// The shell's `freeze`: frozen when nothing keeps the target awake and every frame's current
// document answers that its hook runs; else refused with why.
static void freezeAsked(Target* t, bool frozen) {
  if (!frozen) { t->lifeSeq++; t->lifeAsked.clear(); setFrozen(t, false); reportLife(t); return; }
  if (!t->hidden || t->closing || t->committedGen < 2) { reportLife(t, "not_hidden"); return; }
  if (!lifeFreezable(t)) { reportLife(t, "unsupported"); return; }
  if (t->frozen) { reportLife(t); return; }
  if (!t->lifeAsked.empty()) return;  // the frames are being asked; that answer is this one's
  if (lifeAwake(t)) { reportLife(t, "awake"); return; }
  std::vector<std::string> ids = frameIds(t);
  uint64_t seq = ++t->lifeSeq;
  for (auto it = t->frameLife.begin(); it != t->frameLife.end();)  // frames that are gone
    it = std::find(ids.begin(), ids.end(), it->first) == ids.end() ? t->frameLife.erase(it) : std::next(it);
  for (auto& id : ids) {
    std::u16string k = json::toUtf16(id);
    cef_string_t ks = view(k);
    cef_frame_t* f = t->browser->get_frame_by_identifier(t->browser, &ks);
    if (!f) continue;
    std::u16string name = u"axio.life?";
    cef_string_t n = view(name);
    cef_process_message_t* m = cef::p_cef_process_message_create(&n);
    cef_list_value_t* args = m->get_argument_list(m);
    args->set_int(args, 0, int(seq & 0x7fffffff));
    args->base.release(&args->base);
    t->lifeAsked.insert(id);
    f->send_process_message(f, PID_RENDERER, m);
    f->base.release(&f->base);
  }
  std::vector<std::string> count;
  for (auto& [child, ready] : t->workerReady)
    if (ready < 2) { t->lifeAsked.insert("w:" + child); if (ready == 1) count.push_back(child); }
  if (TestHooks)
    testNote(t->id, "test_life_ask",
         json::object({{"frames", double(ids.size())}, {"asked", double(t->lifeAsked.size())}, {"workers", double(count.size())}}));
  for (auto& child : count) lifeCountWorker(t, child);
  if (t->lifeAsked.empty()) { reportLife(t, "unsupported"); return; }
  uint64_t tid = t->id;
  cef::postUI([tid, seq] {
    auto it = targets.find(tid);
    if (it == targets.end()) return;
    Target* t = it->second;
    if (t->lifeSeq != seq || t->lifeAsked.empty()) return;
    // A frame whose navigation has not committed gets its messages at the commit (CEF queues
    // them): it is excused, and its old document counts as it last reported (pushes, kind 0);
    // a hung frame load cannot keep the tab awake (the shell's load bound).
    bool excused = true;
    for (auto& f : t->lifeAsked) excused = excused && t->frameNavs.count(f);
    t->lifeAsked.clear();
    if (excused) { lifeDecide(t); return; }
    if (TestHooks) testNote(t->id, "test_life_unanswered", json::emptyObject());
    reportLife(t, "unsupported");
  }, LifeAskMs);
}

// The hook's report from one frame (renderer.cc): a change (kind 0), or the answer to the
// freeze's question `seq` (kind 1). Untrusted: a renderer can say anything about its own tab.
static void lifeHookReport(Target* t, const std::string& frame, int kind, int seq, bool hooked, const std::string& state) {
  if (TestHooks)
    testNote(t->id, "test_life_report",
         json::object({{"frame", frame.substr(0, 40)}, {"kind", kind}, {"hooked", hooked}, {"state", state.substr(0, 80)}}));
  bool waitsBefore = false;
  for (auto& [k, f] : t->frameLife) waitsBefore = waitsBefore || f.waits > 0;
  if (hooked) {
    // "<connections>,<waits>,<origin>"
    int conn = 0, waits = 0, used = 0;
    if (std::sscanf(state.c_str(), "%d,%d,%n", &conn, &waits, &used) != 2 || used <= 0) return;
    if (t->frameLife.size() >= LifeFramesMax && !t->frameLife.count(frame)) { t->trackOverflow = true; }
    else t->frameLife[frame] = {std::max(conn, 0), std::max(waits, 0), state.substr(size_t(used))};
  }
  bool waitsAfter = false;
  for (auto& [k, f] : t->frameLife) waitsAfter = waitsAfter || f.waits > 0;
  lifeWake(t);
  if (waitsAfter != waitsBefore)  // a waiter came or went: holders of its origin
    for (auto& [id, u] : targets) if (u != t) { lifeWake(u); reportLife(u); }
  if (kind == 1 && seq == int(t->lifeSeq & 0x7fffffff) && t->lifeAsked.count(frame)) {
    if (!hooked) {
      t->lifeAsked.clear();
      t->lifeSeq++;
      reportLife(t, "unsupported");
      return;
    }
    t->lifeAsked.erase(frame);
    if (t->lifeAsked.empty()) { lifeDecide(t); return; }
  }
  reportLife(t);
}
static void lifeFrameGone(Target* t, const std::string& frame) {
  bool nav = t->frameNavs.erase(frame) > 0;
  if (!t->frameLife.erase(frame)) { if (nav) reportLife(t); return; }
  for (auto& [id, u] : targets) if (u != t) reportLife(u);
  if (t->lifeAsked.erase(frame) && t->lifeAsked.empty()) { lifeDecide(t); return; }
  reportLife(t);
}

// A frame's navigation committed, failed or ended. A cross-site navigation commits in a new
// frame object with its own identifier (CEF 156): then the oldest entry of a frame that is
// not in the tree is that navigation's (a frame that has not committed is not in it either,
// so the tree alone cannot tell; measured with a frame added in the grace).
static void lifeFrameCommitted(Target* t, cef_frame_t* f) {
  if (t->frameNavs.erase(cef::take(f->get_identifier(f)))) { reportLife(t); return; }
  if (t->frameNavs.empty() || !t->browser) return;
  std::vector<std::string> ids = frameIds(t);
  auto oldest = t->frameNavs.end();
  for (auto it = t->frameNavs.begin(); it != t->frameNavs.end(); ++it)
    if (std::find(ids.begin(), ids.end(), it->first) == ids.end() && (oldest == t->frameNavs.end() || it->second < oldest->second))
      oldest = it;
  if (oldest == t->frameNavs.end()) return;
  t->frameNavs.erase(oldest);
  reportLife(t);
}

// Before a command acts on the target (load, reload, history, script) and before it is shown:
// it runs. The shell decides whether it is frozen again.
static void thaw(Target* t) {
  if (t->frozen) { setFrozen(t, false); reportLife(t); }
}

// Drops what one session (prefix "<session>/") tracked.
static void lifeForget(Target* t, const std::string& prefix) {
  auto drop = [&](auto& m) {
    for (auto it = m.lower_bound(prefix); it != m.end();) {
      if (it->compare(0, prefix.size(), prefix) != 0) break;
      it = m.erase(it);
    }
  };
  drop(t->playing);
  drop(t->audioContexts);
  drop(t->sockets);
  drop(t->eventSources);
}
static void lifeTrack(Target* t, std::set<std::string>& s, const std::string& key, bool on, bool& overflow) {
  if (!on) { s.erase(key); return; }
  if (s.size() >= LifeTrackMax) { overflow = true; return; }
  s.insert(key);
}
// Sets up a child session (a frame or worker in another process, flattened) and lets it run.
// Every child but service workers: an attached DevTools client keeps a service worker from
// ever stopping for being idle; its running state comes from the ServiceWorker domain.
static Value lifeAttachFilter() {
  return json::array({json::object({{"type", "service_worker"}, {"exclude", true}}),
                      json::object({{"type", "browser"}, {"exclude", true}}), json::object({{"type", "tab"}, {"exclude", true}}),
                      json::emptyObject()});
}
// A worker runs while its session is set up (no wait, see lifeAttach): sockets it opened
// before `Network` reached it are counted once, for as long as the worker lives. Done at the
// first freeze asked while the worker lives (freezeAsked), never for a shown tab: it walks
// the worker's heap (`queryObjects`), which costs a worker start ~8 ms (cost probe, 300
// workers: 1,100/s without, 125/s with it at every attach).
static void lifeCatchUp(Target* t, const std::string& child, const char* api, std::function<void()> done) {
  uint64_t id = t->id;
  std::string group = std::string("axio-life-") + api;
  auto finish = [id, child, group, done] {
    auto it = targets.find(id);
    if (it != targets.end()) lifeCall(it->second, child, "Runtime.releaseObjectGroup", json::object({{"objectGroup", group}}), [](bool, const Value&) {});
    done();
  };
  lifeCall(t, child, "Runtime.evaluate",
           json::object({{"expression", std::string("typeof ") + api + " === 'function' ? " + api + ".prototype : undefined"},
                         {"objectGroup", group}, {"silent", true}}),
           [id, child, group, api, finish](bool ok, const Value& r) {
             auto it = targets.find(id);
             const Value* res = r.get("result");
             std::string proto = res && res->isObject() ? res->str("objectId") : std::string();
             if (it == targets.end() || !ok || proto.empty()) { finish(); return; }
             lifeCall(it->second, child, "Runtime.queryObjects", json::object({{"prototypeObjectId", proto}, {"objectGroup", group}}),
                      [id, child, api, finish](bool ok, const Value& r) {
                        auto it = targets.find(id);
                        const Value* objects = r.get("objects");
                        std::string list = objects && objects->isObject() ? objects->str("objectId") : std::string();
                        if (it == targets.end() || !ok || list.empty()) { finish(); return; }
                        lifeCall(it->second, child, "Runtime.callFunctionOn",
                                 json::object({{"objectId", list},
                                               {"functionDeclaration",
                                                "function () { let n = 0; for (let i = 0; i < this.length; i++) if (this[i].readyState < 2) n++; return n; }"},
                                               {"returnByValue", true}, {"silent", true}}),
                                 [id, child, api, finish](bool ok, const Value& r) {
                                   auto it = targets.find(id);
                                   const Value* res = r.get("result");
                                   int n = ok && res && res->isObject() ? int(res->num("value")) : 0;
                                   if (it != targets.end() && n > 0 && it->second->sessions.count(child)) {
                                     Target* t = it->second;
                                     for (int i = 0; i < std::min(n, 64); ++i)
                                       lifeTrack(t, t->sockets, child + "/early-" + api + std::to_string(i), true, t->trackOverflow);
                                   }
                                   finish();
                                 });
                      });
           });
}
// The freeze's count of one worker's early sockets (lifeCatchUp), once `Network` is on in it.
static void lifeCountWorker(Target* t, const std::string& child) {
  uint64_t id = t->id, seq = t->lifeSeq;
  auto done = [id, child, seq] {
    auto it = targets.find(id);
    if (it == targets.end()) return;
    Target* t = it->second;
    if (t->workerReady.count(child)) t->workerReady[child] = 2;
    if (t->lifeSeq != seq || !t->lifeAsked.erase("w:" + child)) { lifeWake(t); reportLife(t); return; }
    if (t->lifeAsked.empty()) lifeDecide(t);
  };
  lifeCatchUp(t, child, "WebSocket", [id, child, done] {
    auto it = targets.find(id);
    if (it == targets.end()) return;
    lifeCatchUp(it->second, child, "EventSource", done);
  });
}
static void lifeAttach(Target* t, const std::string& child, const std::string& type, bool waiting) {
  uint64_t id = t->id;
  auto call = [&](const char* method, Value params, std::function<void()> then = {}) {
    lifeCall(t, child, method, std::move(params), [id, method, then](bool ok, const Value&) {
      if (TestHooks && !ok) testNote(id, "test_life_call_failed", json::object({{"method", method}}));
      if (ok && then) then();
    });
  };
  bool worker = type == "worker" || type == "shared_worker";
  if (worker) {
    t->workerReady[child] = 0;
    call("Network.enable", json::object({{"maxTotalBufferSize", 0}, {"maxResourceBufferSize", 0}, {"maxPostDataSize", 0}}),
         [id, child] {
           auto it = targets.find(id);
           if (it == targets.end() || !it->second->workerReady.count(child)) return;
           Target* t = it->second;
           t->workerReady[child] = 1;
           if (t->lifeAsked.count("w:" + child)) lifeCountWorker(t, child);  // a freeze waits for it
         });
  } else if (type == "iframe") {
    call("Media.enable", json::emptyObject());
    call("WebAudio.enable", json::emptyObject());
  }
  // Not paused on start: an out-of-process frame resumed with Runtime.runIfWaitingForDebugger
  // stays paused in its new renderer (CEF 156, measured), so a child runs while it is set
  // up; a worker's early sockets are counted by lifeCatchUp.
  call("Target.setAutoAttach", json::object({{"autoAttach", true}, {"waitForDebuggerOnStart", false}, {"flatten", true},
                                             {"filter", lifeAttachFilter()}}));
  if (waiting) call("Runtime.runIfWaitingForDebugger", json::emptyObject());
}

// DevTools events of the lifecycle domains, from the page ("") or a flattened session.
static void lifeEvent(Target* t, const std::string& session, const std::string& method, const Value& p) {
  std::string key = session + "/";
  if (method == "Network.webSocketCreated") {
    lifeTrack(t, t->sockets, key + p.str("requestId"), true, t->trackOverflow);
  } else if (method == "Network.webSocketClosed") {
    t->sockets.erase(key + p.str("requestId"));
  } else if (method == "Network.requestWillBeSent") {
    if (p.str("type") != "EventSource") return;
    lifeTrack(t, t->eventSources, key + p.str("requestId"), true, t->trackOverflow);
  } else if (method == "Network.loadingFinished" || method == "Network.loadingFailed") {
    if (t->eventSources.erase(key + p.str("requestId")) == 0) return;
  } else if (method == "ServiceWorker.workerVersionUpdated") {
    if (!session.empty()) return;
    const Value* versions = p.get("versions");
    if (!versions || !versions->isArray()) return;
    for (auto& v : versions->items) {
      const std::string& id = v.str("versionId");
      const std::string& run = v.str("runningStatus");
      bool ours = false;
      if (const Value* c = v.get("controlledClients"); c && c->isArray())
        for (auto& client : c->items) ours = ours || (client.isString() && !t->mainFrame.empty() && client.text == t->mainFrame);
      bool on = ours && (run == "running" || run == "starting");
      lifeTrack(t, t->serviceWorkers, id, on, t->trackOverflow);
    }
  } else if (method == "Media.playerEventsAdded") {
    const Value* events = p.get("events");
    if (!events || !events->isArray()) return;
    std::string player = key + p.str("playerId");
    for (auto& e : events->items) {
      const std::string& value = e.str("value");
      if (value.find("kPause") != std::string::npos || value.find("kEnded") != std::string::npos ||
          value.find("Destroyed") != std::string::npos)
        t->playing.erase(player);
      else if (value.find("kPlay") != std::string::npos)
        lifeTrack(t, t->playing, player, true, t->audioOverflow);
    }
  } else if (method == "WebAudio.contextCreated" || method == "WebAudio.contextChanged") {
    const Value* c = p.get("context");
    if (!c || !c->isObject()) return;
    bool on = c->str("contextType") == "realtime" && c->str("contextState") == "running";
    lifeTrack(t, t->audioContexts, key + c->str("contextId"), on, t->audioOverflow);
  } else if (method == "WebAudio.contextWillBeDestroyed") {
    t->audioContexts.erase(key + p.str("contextId"));
  } else if (method == "Target.targetCreated" || method == "Target.targetInfoChanged") {
    if (!session.empty()) return;
    const Value* info = p.get("targetInfo");
    if (!info || !info->isObject() || info->str("type") != "shared_worker") return;
    const std::string& id = info->str("targetId");
    if (t->sharedWorkers.count(id) || t->sharedWorkers.size() < LifeTrackMax) t->sharedWorkers[id] = workerOrigin(info->str("url"));
    else t->trackOverflow = true;
  } else if (method == "Target.targetDestroyed") {
    if (!session.empty() || !t->sharedWorkers.erase(p.str("targetId"))) return;
  } else if (method == "Target.attachedToTarget") {
    std::string child = p.str("sessionId");
    if (child.empty()) return;
    const Value* info = p.get("targetInfo");
    std::string type = info && info->isObject() ? info->str("type") : std::string();
    t->sessions[child] = type;
    if (TestHooks)
      testNote(t->id, "test_attached",
           json::object({{"type", type}, {"sessions", double(t->sessions.size())}, {"waiting", p.flag("waitingForDebugger")}}));
    lifeAttach(t, child, type, p.flag("waitingForDebugger"));
  } else if (method == "Target.detachedFromTarget") {
    std::string child = p.str("sessionId");
    t->sessions.erase(child);
    t->workerReady.erase(child);
    lifeForget(t, child + "/");
    if (t->lifeAsked.erase("w:" + child) && t->lifeAsked.empty()) { lifeDecide(t); return; }
  } else {
    return;
  }
  lifeWake(t);
  reportLife(t);  // sends only what changed
}

// The page's main frame committed a new document (Page.frameNavigated, in order with the
// page's own events): the old document's floods no longer count (recheck 2, finding 7). Its
// frames' hook reports are replaced by the new documents' own.
static void lifeNavigated(Target* t) {
  lifeForget(t, "/");
  t->trackOverflow = t->audioOverflow = false;
  reportLife(t);
}

// Accessibility: cef_value_t -> ax::Value (bounded), as core/a11y_bridge.inc does.
static bool axConvert(cef_value_t* v, ax::Value& out, int depth, size_t& budget);
static bool axConvertDictionary(cef_dictionary_value_t* d, ax::Value& out, int depth, size_t& budget) {
  out.type = ax::Value::Type::Dict;
  cef_string_list_t keys = cef::p_cef_string_list_alloc();
  d->get_keys(d, keys);
  size_t n = cef::p_cef_string_list_size(keys);
  bool ok = true;
  for (size_t i = 0; i < n && ok; ++i) {
    cef_string_t key{};
    cef::p_cef_string_list_value(keys, i, &key);
    std::string k = utf8(&key);
    cef_value_t* child = d->get_value(d, &key);
    if (key.dtor) key.dtor(key.str);
    if (!child) continue;
    ax::Value converted;
    ok = axConvert(child, converted, depth + 1, budget);
    child->base.release(&child->base);
    out.fields.emplace_back(std::move(k), std::move(converted));
  }
  cef::p_cef_string_list_free(keys);
  return ok;
}
static bool axConvert(cef_value_t* v, ax::Value& out, int depth, size_t& budget) {
  if (!v || depth > 64 || budget == 0) return false;
  --budget;
  switch (v->get_type(v)) {
    case VTYPE_BOOL: out.type = ax::Value::Type::Bool; out.boolean = v->get_bool(v); return true;
    case VTYPE_INT: out.type = ax::Value::Type::Number; out.number = v->get_int(v); return true;
    case VTYPE_DOUBLE: out.type = ax::Value::Type::Number; out.number = v->get_double(v); return true;
    case VTYPE_STRING: {
      out.type = ax::Value::Type::String;
      out.text = cef::take(v->get_string(v));
      if (out.text.size() > 65536) out.text.resize(65536);
      return true;
    }
    case VTYPE_DICTIONARY: {
      cef_dictionary_value_t* d = v->get_dictionary(v);
      bool ok = d && axConvertDictionary(d, out, depth, budget);
      if (d) d->base.release(&d->base);
      return ok;
    }
    case VTYPE_LIST: {
      out.type = ax::Value::Type::List;
      cef_list_value_t* l = v->get_list(v);
      if (!l) return false;
      size_t n = l->get_size(l);
      bool ok = true;
      for (size_t i = 0; i < n && ok; ++i) {
        cef_value_t* child = l->get_value(l, i);
        ax::Value converted;
        ok = axConvert(child, converted, depth + 1, budget);
        if (child) child->base.release(&child->base);
        out.items.push_back(std::move(converted));
      }
      l->base.release(&l->base);
      return ok;
    }
    default: out.type = ax::Value::Type::Null; return true;
  }
}
static double nowMs() { return double(plat::nowNs()) / 1e6; }
static void axFlush(uint64_t id) {
  auto it = targets.find(id);
  if (it == targets.end()) return;
  Target* t = it->second;
  t->a11yScheduled = false;
  if (!t->a11y || !t->hasConfig) return;
  // Only the tree of the document on screen (§12): a newer one waits for its first paint.
  if (t->pendingGen) { t->a11yScheduled = true; cef::postUI([id] { axFlush(id); }, 100); return; }
  for (const std::string& line : t->mirror.flush(std::to_string(id), t->config.width, t->config.height,
                                                 t->config.scale / 120.0, nowMs())) {
    // axio-control/1 has no accessibility route (§21.6 is /2): test builds write the
    // updates to the results file; product builds keep the mirror off (`ax_enable` is /2).
    if (TestHooks && !init.testDir.empty()) {
      std::string event = "{\"event\":\"a11y\",\"target\":" + std::to_string(id) + ",\"gen\":" +
                          std::to_string(t->shownGen) + ",\"update\":" + line + "}";
      testLog.emit(id, EventClass::Critical, event);
    }
  }
  if (t->mirror.pending() && t->mirror.outstanding() < ax::MaxOutstanding) {
    t->a11yScheduled = true;
    cef::postUI([id] { axFlush(id); }, 100);
  }
}
static void axSchedule(Target* t) {
  if (t->a11yScheduled) return;
  t->a11yScheduled = true;
  cef::postUI([id = t->id] { axFlush(id); }, 100);
}

static void configureHandlers() {
  app.api.get_browser_process_handler = [](cef_app_t*) { return processHandler.retain(); };
  app.api.on_before_command_line_processing = [](cef_app_t*, const cef_string_t* type, cef_command_line_t* line) {
    if (type && type->length) return;  // browser process only
    // Fixed, reviewed switches; never caller supplied (README "Knobs").
    // Back-forward cache off: a restored page has no first-paint signal (no security effect).
    std::u16string disable = u"disable-back-forward-cache";
    cef_string_t d = view(disable);
    line->append_switch(line, &d);
    // macOS: no app-bundle clone at launch and no clone-cleanup process at exit (Chromium's
    // protection against in-place updates; the shell owns updates). Without this, a cleanup
    // helper outlives every host by design and idle exit never reaches zero processes.
    std::u16string features = u"disable-features", off = u"MacAppCodeSignClone";
    cef_string_t f = view(features), o = view(off);
    line->append_switch_with_value(line, &f, &o);
#ifdef __linux__
    // Linux: windowless rendering needs no display server; the headless ozone backend keeps
    // the host off X11/Wayland (page clipboard is then process-local, as in the v1 host).
    std::u16string ozone = u"ozone-platform", headless = u"headless";
    cef_string_t oz = view(ozone), hl = view(headless);
    line->append_switch_with_value(line, &oz, &hl);
#endif
    if (TestHooks && init.mockKeychain) {
      std::u16string mock = u"use-mock-keychain";
      cef_string_t m = view(mock);
      line->append_switch(line, &m);
    }
    if (TestHooks && init.mapHosts) {
      std::u16string name = u"host-resolver-rules", value = u"MAP * 127.0.0.1";
      cef_string_t n = view(name), v = view(value);
      line->append_switch_with_value(line, &n, &v);
    }
  };
  client.api.get_life_span_handler = [](cef_client_t*) { return lifespan.retain(); };
  client.api.get_render_handler = [](cef_client_t*) { return render.retain(); };
  client.api.get_display_handler = [](cef_client_t*) { return display.retain(); };
  client.api.get_load_handler = [](cef_client_t*) { return loading.retain(); };
  client.api.get_request_handler = [](cef_client_t*) { return request.retain(); };
  client.api.get_keyboard_handler = [](cef_client_t*) { return keyboard.retain(); };
  client.api.get_permission_handler = [](cef_client_t*) { return permissions.retain(); };
  client.api.get_jsdialog_handler = [](cef_client_t*) { return jsDialogs.retain(); };
  client.api.get_dialog_handler = [](cef_client_t*) { return dialogs.retain(); };
  client.api.get_download_handler = [](cef_client_t*) { return downloads.retain(); };
  client.api.get_context_menu_handler = [](cef_client_t*) { return contextMenu.retain(); };
  client.api.get_frame_handler = [](cef_client_t*) { return frames.retain(); };
  frames.api.on_frame_detached = [](cef_frame_handler_t*, cef_browser_t* b, cef_frame_t* f) {
    AXIO_HOLD(b); AXIO_HOLD(f);
    Target* t = targetOf(b);
    if (t && f) lifeFrameGone(t, cef::take(f->get_identifier(f)));
  };

  // Renderer reports (untrusted: a compromised renderer can say anything about its own tab).
  client.api.on_process_message_received = [](cef_client_t*, cef_browser_t* b, cef_frame_t* f, cef_process_id_t source,
                                              cef_process_message_t* message) -> int {
    AXIO_HOLD(b); AXIO_HOLD(f); AXIO_HOLD(message);
    Target* t = targetOf(b);
    if (!t || source != PID_RENDERER || !f) return 1;
    std::string name = cef::take(message->get_name(message));
    cef_list_value_t* args = message->get_argument_list(message);
    cef::Held heldArgs{args ? &args->base : nullptr};
    if (!args) return 1;
    if (name == "axio.life") {  // any frame: the lifecycle hook (renderer.cc)
      if (args->get_size(args) != 4 || args->get_type(args, 0) != VTYPE_INT || args->get_type(args, 1) != VTYPE_INT ||
          args->get_type(args, 2) != VTYPE_BOOL || args->get_type(args, 3) != VTYPE_STRING)
        return 1;
      std::string state = cef::take(args->get_string(args, 3));
      if (state.size() > 512) return 1;
      if (args->get_int(args, 0) == 2) {  // the hook could not be installed there: why (it stays unhooked)
        if (TestHooks) testNote(t->id, "test_life_hook_failed", json::object({{"why", state}}));
        return 1;
      }
      lifeHookReport(t, cef::take(f->get_identifier(f)), args->get_int(args, 0), args->get_int(args, 1),
                     args->get_bool(args, 2) != 0, state);
      return 1;
    }
    if (!f->is_main(f)) return 1;
    if (name == "axio.origin" && args->get_size(args) == 2 && args->get_type(args, 0) == VTYPE_INT &&
        args->get_type(args, 1) == VTYPE_STRING) {
      std::string origin = cef::take(args->get_string(args, 1));
      onBlankOrigin(t, args->get_int(args, 0), origin.size() <= 4096 ? origin : std::string());
    } else if (name == "axio.focus" && args->get_size(args) == 6) {
      for (size_t i = 0; i < 6; ++i)
        if (args->get_type(args, i) != (i < 2 ? VTYPE_BOOL : VTYPE_INT)) return 1;
      t->editable = args->get_bool(args, 0);
      t->password = args->get_bool(args, 1) && t->editable;
      // Element bounds come in device pixels; TEXT_INPUT carries logical px (contract §5.3).
      double scale = t->hasConfig ? t->config.scale / 120.0 : 1.0;
      auto logical = [scale](int v) { return int32_t(std::lround(v / scale)); };
      t->caret = {logical(args->get_int(args, 2)), logical(args->get_int(args, 3)),
                  std::max(0, logical(args->get_int(args, 4))), std::max(0, logical(args->get_int(args, 5)))};
      t->textDirty = true;
      scheduleLatest();
    }
    return 1;
  };

  processHandler.api.on_context_initialized = [](cef_browser_process_handler_t*) {
    testNote(0, "ready", json::object({{"pid", int(getpid())}}), EventClass::Critical);
    startChannels();
  };

  lifespan.api.on_after_created = [](cef_life_span_handler_t*, cef_browser_t* b) {
    if (creating.empty()) { b->base.release(&b->base); return; }
    Target* t = creating.front();
    creating.pop_front();
    --pendingCreates;
    t->browser = b;  // keeps the reference CEF passed
    t->browserId = b->get_identifier(b);
    byBrowser[t->browserId] = t;
    // First paint evidence: Page lifecycle events over the in-process DevTools protocol.
    WITH_HOST(t, h) {
      t->devtools = h->add_dev_tools_message_observer(h, devtools.retain());
      h->set_windowless_frame_rate(h, std::min<int>(120, t->config.rate ? t->config.rate : 60));
      h->was_hidden(h, t->hidden);
    }
    sendDevtools(t, "{\"id\":1,\"method\":\"Page.enable\"}");
    sendDevtools(t, "{\"id\":2,\"method\":\"Page.setLifecycleEventsEnabled\",\"params\":{\"enabled\":true}}");
    sendDevtools(t, "{\"id\":3,\"method\":\"Page.getFrameTree\"}");
    // Lifecycle (§21.9): what keeps the target awake, in the page and in every frame and
    // worker of another process.
    static_assert(DevtoolsMedia == 6 && DevtoolsWebAudio == 7);
    sendDevtools(t, "{\"id\":6,\"method\":\"Media.enable\"}");
    sendDevtools(t, "{\"id\":7,\"method\":\"WebAudio.enable\"}");
    sendDevtools(t, json::write(json::object(
                        {{"id", DevtoolsAttach},
                         {"method", "Target.setAutoAttach"},
                         {"params", json::object({{"autoAttach", true}, {"waitForDebuggerOnStart", false}, {"flatten", true},
                                                  {"filter", lifeAttachFilter()}})}})));
    // No `Network` here: the page's and its frames' connections come from the renderer hook.
    sendDevtools(t, json::write(json::object({{"id", DevtoolsServiceWorker}, {"method", "ServiceWorker.enable"}})));
    sendDevtools(t, json::write(json::object({{"id", DevtoolsDiscover}, {"method", "Target.setDiscoverTargets"},
                                              {"params", json::object({{"discover", true},
                                                                       {"filter", json::array({json::object({{"type", "shared_worker"}})})}})}})));
    testNote(t->id, "created", json::object({{"browser", t->browserId}}), EventClass::Critical);
  };
  lifespan.api.on_before_popup = [](cef_life_span_handler_t*, cef_browser_t* b, cef_frame_t* f, int, const cef_string_t* url,
                                    const cef_string_t*, cef_window_open_disposition_t, int gesture, const cef_popup_features_t*,
                                    cef_window_info_t*, cef_client_t**, cef_browser_settings_t*, cef_dictionary_value_t**,
                                    int*) -> int {
    AXIO_HOLD(b); AXIO_HOLD(f);
    // The engine opens no window: a pop-up is refused here and counted (`notice`
    // blocked_popup, latest-state). The first of a document whose address fits also goes to
    // the shell as a `new_window` request (§7.4, one pending per target): the shell decides,
    // and on allow opens the tab itself (Shell::open_window) and answers; either answer
    // only closes the request here.
    if (Target* t = targetOf(b)) {
      ++t->popups;
      emit(t->id, EventClass::Latest, "notice",
           json::object({{"gen", t->committedGen}, {"kind", "blocked_popup"}, {"count", double(t->popups)}}), "notice:popup");
      std::string u = utf8(url);
      if (u.empty()) u = "about:blank";
      if (t->popupReq == 0 && t->committedGen > 0 && u.size() <= MaxUrl && noControl(u)) {
        t->popupReq = ++lastReq;
        emit(t->id, EventClass::Critical, "new_window",
             json::object({{"gen", t->committedGen}, {"req", double(t->popupReq)}, {"url", u}, {"user_gesture", gesture != 0}}));
      }
      if (u.size() > MaxUrl) u.resize(MaxUrl);
      testNote(t->id, "new_window", json::object({{"gen", t->committedGen}, {"url", u}, {"user_gesture", gesture != 0}}));
    }
    return 1;
  };
  lifespan.api.do_close = [](cef_life_span_handler_t*, cef_browser_t* b) { AXIO_HOLD(b); return 0; };
  lifespan.api.on_before_close = [](cef_life_span_handler_t*, cef_browser_t* b) {
    AXIO_HOLD(b);
    Target* t = targetOf(b);
    if (!t) return;
    if (t->devtools) { t->devtools->base.release(&t->devtools->base); t->devtools = nullptr; }
    dropWaiting(t, "closed");
    for (Ring* ring : {&t->content, &t->popup})
      for (auto& s : ring->slots) plat::bufferDestroy(s.buffer);  // the shell keeps its own references
    byBrowser.erase(t->browserId);
    targets.erase(t->id);
    if (accessibilityBrowser == t->browser) accessibilityBrowser = nullptr;
    t->browser->base.release(&t->browser->base);
    testNote(t->id, "closed", json::object({{"frames", t->framesSent}, {"stale_frames", t->framesStale},
                                            {"skipped_frames", t->framesSkipped}, {"inputs_dropped", t->inputsDropped}}),
             EventClass::Critical);
    delete t;
    if (targets.empty() && pendingCreates == 0 && quitAsked && !quitting) {
      quitting = true;
      cef::p_cef_quit_message_loop();
    }
  };

  render.api.get_view_rect = [](cef_render_handler_t*, cef_browser_t* b, cef_rect_t* r) {
    AXIO_HOLD(b);
    Target* t = targetOf(b);
    *r = {0, 0, 800, 600};
    if (t && t->hasConfig) *r = {0, 0, int(t->config.width), int(t->config.height)};
  };
  render.api.get_screen_info = [](cef_render_handler_t*, cef_browser_t* b, cef_screen_info_t* info) -> int {
    AXIO_HOLD(b);
    Target* t = targetOf(b);
    float scale = t && t->hasConfig ? float(t->config.scale) / 120.0f : 1.0f;
    int w = t && t->hasConfig ? int(t->config.width) : 800, h = t && t->hasConfig ? int(t->config.height) : 600;
    info->device_scale_factor = scale;
    info->depth = 32;
    info->depth_per_component = 8;
    info->rect = {0, 0, w, h};
    info->available_rect = info->rect;
    return 1;
  };
  render.api.on_accelerated_paint = [](cef_render_handler_t*, cef_browser_t* b, cef_paint_element_type_t type, size_t,
                                       const cef_rect_t*, const cef_accelerated_paint_info_t* info) {
    AXIO_HOLD(b);
    Target* t = targetOf(b);
    if (!t || !info) return;
    int w = info->extra.visible_rect.width, h = info->extra.visible_rect.height;
    if (w <= 0 || h <= 0) { w = info->extra.coded_size.width; h = info->extra.coded_size.height; }
    sendFrame(t, type == PET_POPUP ? RolePopup : RoleContent, w, h, info, nullptr);
  };
  render.api.on_paint = [](cef_render_handler_t*, cef_browser_t* b, cef_paint_element_type_t type, size_t, const cef_rect_t*,
                           const void* buffer, int w, int h) {
    AXIO_HOLD(b);
    Target* t = targetOf(b);
    if (!t || !buffer) return;
    sendFrame(t, type == PET_POPUP ? RolePopup : RoleContent, w, h, nullptr, buffer);
  };
  render.api.on_popup_show = [](cef_render_handler_t*, cef_browser_t* b, int show) {
    AXIO_HOLD(b);
    Target* t = targetOf(b);
    if (!t) return;
    if (!show && t->popupShown && (agreed & CapPopupSurfaces)) plat::surfaceSend(surfaceHideMsg(t->id));
    t->popupShown = show != 0;
  };
  render.api.on_popup_size = [](cef_render_handler_t*, cef_browser_t* b, const cef_rect_t* rect) {
    AXIO_HOLD(b);
    if (Target* t = targetOf(b)) if (rect) t->popupRect = *rect;
  };
  render.api.on_virtual_keyboard_requested = [](cef_render_handler_t*, cef_browser_t* b, cef_text_input_mode_t mode) {
    AXIO_HOLD(b);
    if (Target* t = targetOf(b)) { t->inputMode = mode; t->textDirty = true; scheduleLatest(); }
  };
  render.api.on_ime_composition_range_changed = [](cef_render_handler_t*, cef_browser_t* b, const cef_range_t*, size_t count,
                                                   cef_rect_t const* bounds) {
    AXIO_HOLD(b);
    Target* t = targetOf(b);
    if (!t || !count || !bounds) return;
    const cef_rect_t& last = bounds[count - 1];
    t->caret = {last.x + last.width, last.y, 1, std::max(1, last.height)};
    t->textDirty = true;
    scheduleLatest();
  };
  render.api.get_accessibility_handler = [](cef_render_handler_t*) { return accessibility.retain(); };
  accessibility.api.on_accessibility_tree_change = [](cef_accessibility_handler_t*, cef_value_t* value) {
    AXIO_HOLD(value);
    // CEF gives no browser here; one browser has accessibility on at a time (the focused tab).
    for (auto& [id, t] : targets) {
      if (!t->a11y) continue;
      ax::Value converted;
      size_t budget = 200000;
      if (axConvert(value, converted, 0, budget)) t->mirror.treeChange(converted, nowMs());
      axSchedule(t);
      break;
    }
  };
  accessibility.api.on_accessibility_location_change = [](cef_accessibility_handler_t*, cef_value_t* value) {
    AXIO_HOLD(value);
    for (auto& [id, t] : targets) {
      if (!t->a11y) continue;
      ax::Value converted;
      size_t budget = 200000;
      if (axConvert(value, converted, 0, budget)) t->mirror.locationChange(converted);
      axSchedule(t);
      break;
    }
  };

  display.api.on_media_access_change = [](cef_display_handler_t*, cef_browser_t* b, int video, int audio) {
    AXIO_HOLD(b);
    Target* t = targetOf(b);
    if (!t) return;
    t->capture = video || audio;
    if (t->capture) thaw(t);
    reportLife(t);
  };
  display.api.on_loading_progress_change = [](cef_display_handler_t*, cef_browser_t* b, double progress) {
    AXIO_HOLD(b);
    Target* t = targetOf(b);
    if (!t || !t->loading || !(progress >= 0 && progress <= 1)) return;
    t->progress = progress;
    emit(t->id, EventClass::Latest, "loading", json::object({{"gen", t->committedGen}, {"loading", true}, {"progress", progress}}));
  };
  display.api.on_favicon_urlchange = [](cef_display_handler_t*, cef_browser_t* b, cef_string_list_t urls) {
    AXIO_HOLD(b);
    Target* t = targetOf(b);
    if (!t || t->committedOrigin == "null" || t->committedOrigin.empty() || t->iconRequested == t->committedGen) return;
    auto* host = hostOf(t);
    AXIO_HOLD(host);
    if (!host) return;
    // Bound attempts to two distinct same-origin candidates per document.
    // Do not let callback order downgrade a large icon to a 16 px variant.
    std::string first;
    for (size_t i = 0, n = cef::p_cef_string_list_size(urls); i < n && i < 8; ++i) {
      cef_string_t s{};
      cef::p_cef_string_list_value(urls, i, &s);
      auto url = s.length <= MaxUrl ? utf8(&s) : std::string();
      bool match = url != first && url.find(t->committedOrigin + "/") == 0;
      bool second = match && !first.empty();
      if (match) {
        if (!second) {
          first = url;
          t->iconRequested = t->committedGen;
          t->bestIconSide = 0;
        }
        // is_favicon omits cookies in both directions. Use CEF's normal cache.
        host->download_image(host, &s, 1, 68, 0, &(new SiteIcon(t, i))->api);
      }
      if (s.dtor) s.dtor(s.str);
      if (second) break;
    }
  };
  display.api.on_title_change = [](cef_display_handler_t*, cef_browser_t* b, const cef_string_t* title) {
    AXIO_HOLD(b);
    Target* t = targetOf(b);
    if (!t) return;
    std::string text = utf8(title);
    if (json::utf16Length(text) > 1024) text = json::fromUtf16(json::toUtf16(text).substr(0, 1024));
    emit(t->id, EventClass::Latest, "title", json::object({{"gen", t->committedGen}, {"title", text}}));
  };
  display.api.on_address_change = [](cef_display_handler_t*, cef_browser_t* b, cef_frame_t* f, const cef_string_t* url) {
    AXIO_HOLD(b); AXIO_HOLD(f);
    Target* t = targetOf(b);
    if (!t || !f || !f->is_main(f)) return;
    std::string u = utf8(url);
    if (t->restore != Target::Restore::None || u == t->currentUrl) return;
    if (u.size() > MaxUrl) { urlTooLong(t); return; }  // pushState to an address over the limit (§7.4 rule 7)
    // A cross-document commit's own address comes with its commit (OnLoadStart). Only a
    // committed document's own change is a same-document address.
    if (u == t->committedUrl && t->currentUrl == t->committedUrl) return;
    t->currentUrl = u;
    // Same-document address (fragment, pushState): latest-state of the committed document.
    emit(t->id, EventClass::Latest, "url", json::object({{"gen", t->committedGen}, {"url", u}}));
  };
  display.api.on_cursor_change = [](cef_display_handler_t*, cef_browser_t* b, cef_cursor_handle_t, cef_cursor_type_t type,
                                    const cef_cursor_info_t*) -> int {
    AXIO_HOLD(b);
    Target* t = targetOf(b);
    if (!t) return 1;
    // CSS keyword index (wire.rs CURSOR_KEYWORDS order).
    uint16_t k = 1;
    switch (type) {
      case CT_HAND: k = 5; break; case CT_IBEAM: k = 10; break; case CT_WAIT: k = 7; break; case CT_HELP: k = 4; break;
      case CT_CROSS: k = 9; break; case CT_PROGRESS: k = 6; break; case CT_CELL: k = 8; break; case CT_VERTICALTEXT: k = 11; break;
      case CT_ALIAS: k = 12; break; case CT_COPY: k = 13; break; case CT_MOVE: k = 14; break; case CT_NODROP: k = 15; break;
      case CT_NOTALLOWED: k = 16; break; case CT_GRAB: k = 17; break; case CT_GRABBING: k = 18; break;
      case CT_MIDDLEPANNING: k = 19; break; case CT_COLUMNRESIZE: k = 20; break; case CT_ROWRESIZE: k = 21; break;
      case CT_NORTHRESIZE: k = 22; break; case CT_EASTRESIZE: k = 23; break; case CT_SOUTHRESIZE: k = 24; break;
      case CT_WESTRESIZE: k = 25; break; case CT_NORTHEASTRESIZE: k = 26; break; case CT_NORTHWESTRESIZE: k = 27; break;
      case CT_SOUTHEASTRESIZE: k = 28; break; case CT_SOUTHWESTRESIZE: k = 29; break; case CT_EASTWESTRESIZE: k = 30; break;
      case CT_NORTHSOUTHRESIZE: k = 31; break; case CT_NORTHEASTSOUTHWESTRESIZE: k = 32; break;
      case CT_NORTHWESTSOUTHEASTRESIZE: k = 33; break; case CT_ZOOMIN: k = 34; break; case CT_ZOOMOUT: k = 35; break;
      case CT_NONE: k = 2; break; case CT_CONTEXTMENU: k = 3; break;
      default: k = 1;
    }
    if (k != t->cursor) { t->cursor = k; t->cursorDirty = true; scheduleLatest(); }
    return 1;
  };
  display.api.on_console_message = [](cef_display_handler_t*, cef_browser_t* b, cef_log_severity_t level,
                                      const cef_string_t* message, const cef_string_t*, int) -> int {
    AXIO_HOLD(b);
    Target* t = targetOf(b);
    if (!t) return 1;
    std::string text = utf8(message);
    if (json::utf16Length(text) > 4096) text = json::fromUtf16(json::toUtf16(text).substr(0, 4096));
    if (!json::validUtf8(text)) text = "(invalid)";
    const char* name = level >= LOGSEVERITY_ERROR ? "error" : level == LOGSEVERITY_WARNING ? "warn"
                       : level == LOGSEVERITY_INFO ? "info" : "debug";
    emit(t->id, EventClass::Log, "console", json::object({{"gen", t->committedGen}, {"level", name}, {"message", text}}));
    return 1;
  };

  loading.api.on_load_start = [](cef_load_handler_t*, cef_browser_t* b, cef_frame_t* f, cef_transition_type_t transition) {
    AXIO_HOLD(b); AXIO_HOLD(f);
    Target* t = targetOf(b);
    if (t && f && !f->is_main(f)) { lifeFrameCommitted(t, f); return; }
    if (!t || !f) return;
    onCommit(t, cef::take(f->get_url(f)), int(transition));
  };
  loading.api.on_load_end = [](cef_load_handler_t*, cef_browser_t* b, cef_frame_t* f, int status) {
    AXIO_HOLD(b); AXIO_HOLD(f);
    Target* t = targetOf(b);
    if (t && f && !f->is_main(f)) { lifeFrameCommitted(t, f); return; }
    if (!t || !f) return;
    fprintf(stderr, "axio-cr response status=%d at=%lld\n", status, (long long)lifeNowMs());
    std::string url = cef::take(f->get_url(f));
    if (t->restore == Target::Restore::Blank && url == "about:blank") { askOrigin(t); return; }
    // The committed document's load (cross-document class: one per document).
    critical(t->id, "load", json::object({{"gen", t->committedGen}}));
    testNote(t->id, "load", json::object({{"gen", t->committedGen}, {"http_status", status}}));
    reportSecurity(t);
  };
  loading.api.on_load_error = [](cef_load_handler_t*, cef_browser_t* b, cef_frame_t* f, cef_errorcode_t code,
                                 const cef_string_t*, const cef_string_t* failed) {
    AXIO_HOLD(b); AXIO_HOLD(f);
    Target* t = targetOf(b);
    if (t && f && !f->is_main(f)) { lifeFrameCommitted(t, f); return; }
    if (!t || !f) return;
    fprintf(stderr, "axio-cr load_error code=%d at=%lld\n", int(code), (long long)lifeNowMs());
    std::string u = utf8(failed);
    bool tooLong = u.size() > MaxUrl;  // never navigated to (on_before_browse); kept as a guard
    if (tooLong) u.resize(MaxUrl);
    // Chromium commits its error page for every failure but an abort. A restore that fails
    // reports restore_failed and shows no document: the error page stays unclaimed, so its
    // frames are held (lifecycle) and the shell keeps its panel.
    if (code != ERR_ABORTED && t->restore != Target::Restore::Replacing && !tooLong)
      onCommit(t, u, int(TT_LINK), int(code));
    testNote(t->id, "load_error", json::object({{"gen", t->committedGen}, {"code", int(code)}, {"url", u}}), EventClass::Critical);
    if (code == ERR_ABORTED && !tooLong && t->restore == Target::Restore::None) {
      // No document: that navigation ended without a commit (stopped, superseded, a download
      // or a 204). A shell navigation's end came with Chromium's answer to it (navAnswered,
      // just before, in the same task); otherwise it was the page's own (`nav` 0).
      cef::postUI([id = t->id, u] {
        auto it = targets.find(id);
        if (it == targets.end()) return;
        Target* t = it->second;
        while (!t->shellAborts.empty() && lifeNowMs() - t->shellAborts.front().second > 1000) t->shellAborts.pop_front();
        if (!t->shellAborts.empty()) { t->shellAborts.pop_front(); return; }
        // A shell reload Chromium started and then dropped (another navigation replaced it
        // before its commit). CEF names no identity here, only the address: the oldest started
        // reload of that entry, never one whose document already commits (loader current).
        for (auto i = t->navs.begin(); i != t->navs.end(); ++i) {
          if (!i->reload || !i->ready || i->loader == t->currentLoader || withoutFragment(i->url) != withoutFragment(u)) continue;
          Target::Nav done = *i;
          t->navs.erase(i);
          navEnd(t, done, true);
          return;
        }
        Target::Nav page;
        page.url = u;
        navEnd(t, page, true);
      });
    }
    if (t->restore == Target::Restore::Replacing && code != ERR_ABORTED) restoreFail(t, "load_error");
  };
  loading.api.on_loading_state_change = [](cef_load_handler_t*, cef_browser_t* b, int busy, int back, int forward) {
    AXIO_HOLD(b);
    if (Target* t = targetOf(b)) {
      if (busy && !t->loading) { t->loadStartedMs = lifeNowMs(); t->progress = 0; }
      if (!busy) t->progress = 1;
      emit(t->id, EventClass::Latest, "loading",
           json::object({{"gen", t->committedGen}, {"loading", busy != 0}, {"progress", t->progress}}));
      emit(t->id, EventClass::Latest, "history_state",
           json::object({{"gen", t->committedGen}, {"back", back != 0}, {"forward", forward != 0}}));
      testNote(t->id, "history_state", json::object({{"can_go_back", back != 0}, {"can_go_forward", forward != 0}}));
      t->loading = busy != 0;
      reportZoom(t);
      if (!busy) reportSecurity(t);
      reportLife(t);
    }
  };

  request.api.on_before_browse = [](cef_request_handler_t*, cef_browser_t* b, cef_frame_t* f, cef_request_t* r, int gesture,
                                    int redirect) -> int {
    AXIO_HOLD(b); AXIO_HOLD(f); AXIO_HOLD(r);
    Target* t = targetOf(b);
    if (t && f && !f->is_main(f)) {  // a frame's navigation: loading until it commits (lifecycle)
      if (t->frameNavs.size() < LifeFramesMax) t->frameNavs[cef::take(f->get_identifier(f))] = lifeNowMs();
      reportLife(t);
      return 0;
    }
    if (!t || !f) return 0;
    // An address over the limit is never navigated to: it could commit nothing the shell
    // accepts, and a failure would leave the tab on the old page with no commit. The tab
    // stays on its document; the shell ends it (url_too_long, contract §7.4 rule 7).
    std::string target = cef::take(r->get_url(r));
    int transition = int(r->get_transition_type(r));
    // Whose navigation is decided by Chromium's answers (navAnswered, onCommit), not here.
    // A start of a transition only a shell navigation has is the shell's; any other is the
    // page's own (`nav_start` with `nav` 0, which is all the shell reads of a start).
    // The shell's reload starts within its reload() call.
    bool shellReload = reloadTransition(transition) &&
                       std::any_of(t->navs.begin(), t->navs.end(), [](const Target::Nav& n) { return n.reload && n.ready; });
    bool shellStart = shellTransition(transition) || reloading == t || shellReload;
    if (target.size() > MaxUrl) {
      urlTooLong(t);
      testNote(t->id, "tab_fault", json::object({{"gen", t->committedGen}, {"reason", "url_too_long"}}), EventClass::Critical);
      // A shell navigation cancelled here is answered by Chromium (net::ERR_ABORTED).
      if (t->restore == Target::Restore::Replacing) restoreFail(t, "url_too_long");
      return 1;
    }
    t->lastGesture = gesture != 0;
    t->lastRedirect = redirect != 0;
    testNote(t->id, "nav_started", json::object({{"shell", shellStart}, {"url", target}, {"redirect", redirect != 0},
                                                 {"transition", transition}}));
    // The page's own navigation starts (informational latest-state). Redirects and the
    // restore route's steps are not new starts.
    if (!redirect && !shellStart && t->restore == Target::Restore::None)
      emit(t->id, EventClass::Latest, "nav_start", json::object({{"gen", t->committedGen}, {"nav", 0}, {"url", target}}));
    return 0;
  };
  request.api.on_render_process_terminated = [](cef_request_handler_t*, cef_browser_t* b, cef_termination_status_t status,
                                                int code, const cef_string_t*) {
    AXIO_HOLD(b);
    Target* t = targetOf(b);
    if (!t) return;
    // Tab state (§7.4): ends this tab's document only; the host and its other tabs go on.
    critical(t->id, "content_crash", json::object({{"gen", t->committedGen}}));
    testNote(t->id, "renderer_gone", json::object({{"gen", t->committedGen}, {"status", int(status)}, {"code", code}}),
             EventClass::Critical);
    if (t->restore != Target::Restore::None) restoreFail(t, "renderer_gone");
    // A navigation ready to commit in that renderer never commits: it ended.
    std::deque<Target::Nav> ended;
    for (auto i = t->navs.begin(); i != t->navs.end();)
      if (i->ready) { ended.push_back(*i); i = t->navs.erase(i); } else ++i;
    for (auto& e : ended) navEnd(t, e, true);
  };
  // "Page unresponsive" (Chromium's hang monitor, 15 s without input handled): tab state, the
  // default behaviour (keep waiting) is kept; the shell shows it and decides.
  request.api.on_render_process_unresponsive = [](cef_request_handler_t*, cef_browser_t* b,
                                                  cef_unresponsive_process_callback_t* callback) -> int {
    AXIO_HOLD(b);
    if (callback) callback->base.release(&callback->base);
    if (Target* t = targetOf(b)) critical(t->id, "content_hang", json::object({{"gen", t->committedGen}, {"responsive", false}}));
    return 0;
  };
  request.api.on_render_process_responsive = [](cef_request_handler_t*, cef_browser_t* b) {
    AXIO_HOLD(b);
    if (Target* t = targetOf(b)) critical(t->id, "content_hang", json::object({{"gen", t->committedGen}, {"responsive", true}}));
  };

  keyboard.api.on_key_event = [](cef_keyboard_handler_t*, cef_browser_t* b, const cef_key_event_t*, cef_event_handle_t) -> int {
    AXIO_HOLD(b);
    return 0;
  };
  // Every page-driven request is refused here until the control schema has its prompts
  // (contract §7.4 "page-driven request"); refused is the user's "no".
  permissions.api.on_show_permission_prompt = [](cef_permission_handler_t*, cef_browser_t* b, uint64_t, const cef_string_t*,
                                                 uint32_t, cef_permission_prompt_callback_t* cb) -> int {
    AXIO_HOLD(b);
    if (cb) { cb->cont(cb, CEF_PERMISSION_RESULT_DENY); cb->base.release(&cb->base); }
    return 1;
  };
  permissions.api.on_request_media_access_permission = [](cef_permission_handler_t*, cef_browser_t* b, cef_frame_t* f,
                                                          const cef_string_t*, uint32_t, cef_media_access_callback_t* cb) -> int {
    AXIO_HOLD(b); AXIO_HOLD(f);
    if (cb) { cb->cancel(cb); cb->base.release(&cb->base); }
    return 1;
  };
  jsDialogs.api.on_jsdialog = [](cef_jsdialog_handler_t*, cef_browser_t* b, const cef_string_t*, cef_jsdialog_type_t,
                                 const cef_string_t*, const cef_string_t*, cef_jsdialog_callback_t* cb, int* suppress) -> int {
    AXIO_HOLD(b);
    if (cb) cb->base.release(&cb->base);
    *suppress = 1;
    return 0;
  };
  jsDialogs.api.on_before_unload_dialog = [](cef_jsdialog_handler_t*, cef_browser_t* b, const cef_string_t*, int,
                                             cef_jsdialog_callback_t* cb) -> int {
    AXIO_HOLD(b);
    if (cb) { std::u16string empty; cef_string_t e = view(empty); cb->cont(cb, 1, &e); cb->base.release(&cb->base); }
    return 1;
  };
  dialogs.api.on_file_dialog = [](cef_dialog_handler_t*, cef_browser_t* b, cef_file_dialog_mode_t, const cef_string_t*,
                                  const cef_string_t*, cef_string_list_t, cef_string_list_t, cef_string_list_t,
                                  cef_file_dialog_callback_t* cb) -> int {
    AXIO_HOLD(b);
    if (cb) { cb->cancel(cb); cb->base.release(&cb->base); }
    return 1;
  };
  downloads.api.can_download = [](cef_download_handler_t*, cef_browser_t* b, const cef_string_t*, const cef_string_t*) -> int {
    AXIO_HOLD(b);
    return 0;
  };
  contextMenu.api.on_before_context_menu = [](cef_context_menu_handler_t*, cef_browser_t* b, cef_frame_t* f,
                                              cef_context_menu_params_t* p, cef_menu_model_t* model) {
    AXIO_HOLD(b); AXIO_HOLD(f); AXIO_HOLD(p); AXIO_HOLD(model);
    if (model) model->clear(model);  // the shell owns the menu, even in fullscreen
    Target* t = targetOf(b);
    if (!t || !p || t->hidden || !t->committedGen) return;
    std::string link = cef::take(p->get_link_url(p));
    if (link.size() > MaxUrl || (link.find("http://") != 0 && link.find("https://") != 0)) link.clear();
    bool selection = (p->get_edit_state_flags(p) & CM_EDITFLAG_CAN_COPY) != 0;
    emit(t->id, EventClass::Latest, "page_menu", json::object({{"gen", t->committedGen}, {"link", link},
        {"selection", selection}, {"editable", p->is_editable(p) != 0}}));
  };

  devtools.api.on_dev_tools_message = [](cef_dev_tools_message_observer_t*, cef_browser_t* b, const void* message,
                                         size_t size) -> int {
    AXIO_HOLD(b);
    // Messages of flattened child sessions (frames and workers in other processes, §21.9):
    // CEF's parsed callbacks drop the session id, so they are read here and not passed on.
    if (!message || size > (1u << 20)) return 0;
    std::string_view raw(static_cast<const char*>(message), size);
    if (raw.find("\"sessionId\"") == std::string_view::npos) return 0;
    Target* t = targetOf(b);
    Value v;
    if (!t || !json::parse(raw, v) || !v.isObject() || v.str("sessionId").empty()) return 0;
    if (const Value* id = v.get("id"); id && id->isNumber()) {
      const Value* result = v.get("result");
      lifeAnswer(int(id->number), result && !v.has("error"), result ? *result : Value());
    } else if (const Value* params = v.get("params"); params && params->isObject()) {
      lifeEvent(t, v.str("sessionId"), v.str("method"), *params);
    }
    return 1;
  };
  devtools.api.on_dev_tools_event = [](cef_dev_tools_message_observer_t*, cef_browser_t* b, const cef_string_t* method,
                                       const void* params, size_t size) {
    AXIO_HOLD(b);
    Target* t = targetOf(b);
    if (!t || !params || size > (1u << 20)) return;
    std::string m = utf8(method);
    if (TestHooks) {
      std::string p(static_cast<const char*>(params), std::min<size_t>(size, 400));
      if (!json::validUtf8(p)) p = "?";
      testNote(t->id, "test_devtools", json::object({{"method", m}, {"params", p}, {"pending", t->pendingGen},
                                                                  {"main", t->mainFrame}}));
    }
    bool life = m.rfind("Media.", 0) == 0 || m.rfind("WebAudio.", 0) == 0 || m.rfind("Target.", 0) == 0 ||
                m == "Network.webSocketCreated" || m == "Network.webSocketClosed" || m == "Network.requestWillBeSent" ||
                m == "Network.loadingFinished" || m == "Network.loadingFailed" || m == "ServiceWorker.workerVersionUpdated";
    if (!life && m != "Page.lifecycleEvent" && m != "Page.frameNavigated" && m != "Page.navigatedWithinDocument" &&
        m != "Page.frameStartedNavigating")
      return;
    Value v;
    if (!json::parse(std::string_view(static_cast<const char*>(params), size), v) || !v.isObject()) return;
    if (life) { lifeEvent(t, "", m, v); return; }
    if (m == "Page.lifecycleEvent") {
      lifecycle(t, v.str("frameId"), v.str("loaderId"), v.str("name"));
    } else if (m == "Page.navigatedWithinDocument") {
      renamed(t, v.str("frameId"));
    } else if (m == "Page.frameStartedNavigating") {
      startedNavigating(t, v.str("frameId"), v.str("loaderId"), v.str("navigationType"));
    } else {
      const Value* frame = v.get("frame");
      if (frame && frame->isObject() && !frame->has("parentId")) {
        lifeNavigated(t);
        navigated(t, frame->str("id"), frame->str("loaderId"), frame->str("url"));
        lifecycle(t, frame->str("id"), frame->str("loaderId"), "<navigated>");
      }
    }
  };
  devtools.api.on_dev_tools_method_result = [](cef_dev_tools_message_observer_t*, cef_browser_t* b, int id, int success,
                                               const void* result, size_t size) {
    AXIO_HOLD(b);
    Target* t = targetOf(b);
    if (!t || !result || size > (1u << 20)) return;
    Value v;
    if (!json::parse(std::string_view(static_cast<const char*>(result), size), v) || !v.isObject()) return;
    if (id >= LifeCallBase) { lifeAnswer(id, success != 0, v); return; }
    if (id >= DevtoolsMedia && id <= DevtoolsDiscover) {
      static_assert(DevtoolsWebAudio == DevtoolsMedia + 1 && DevtoolsAttach == DevtoolsMedia + 2 &&
                    DevtoolsServiceWorker == DevtoolsMedia + 3 && DevtoolsDiscover == DevtoolsMedia + 4);
      bool* ok[] = {&t->mediaOk, &t->webAudioOk, &t->attachOk, &t->serviceWorkerOk, &t->discoverOk};
      *ok[id - DevtoolsMedia] = success != 0;
      reportLife(t);
      return;
    }
    if (id >= (1 << 24)) {
      DevtoolsCall kind = DevtoolsCall(id >> 24);
      uint64_t gen = uint64_t(id & 0xffffff);
      // Generations past 2^24 wrap here; a wrapped reply names no pending generation.
      if (t->pendingGen && (t->pendingGen & 0xffffff) == gen) gen = t->pendingGen;
      if (kind == CallFrameTree) { if (success) onFrameTree(t, gen, v); else onFrameTree(t, gen, Value()); }
      else onProbeReply(t, kind, gen, success != 0, v);
      return;
    }
    if (id != 3 || !success) return;
    const Value* tree = v.get("frameTree");
    const Value* frame = tree && tree->isObject() ? tree->get("frame") : nullptr;
    if (!frame || !frame->isObject() || frame->str("id").empty()) return;
    t->mainFrame = frame->str("id");
    std::deque<std::array<std::string, 3>> early;
    early.swap(t->early);
    for (auto& [f, loader, name] : early) lifecycle(t, f, loader, name);
  };
}

// ---- Input (surface channel, UI thread) ---------------------------------------------------
static int cefModifiers(uint32_t m, uint16_t buttons = 0) {
  int f = 0;
  if (m & 1) f |= EVENTFLAG_SHIFT_DOWN;
  if (m & 2) f |= EVENTFLAG_CONTROL_DOWN;
  if (m & 4) f |= EVENTFLAG_ALT_DOWN;
  if (m & 8) f |= EVENTFLAG_COMMAND_DOWN;
  if (m & 16) f |= EVENTFLAG_CAPS_LOCK_ON;
  if (m & 32) f |= EVENTFLAG_NUM_LOCK_ON;
  if (m & 128) f |= EVENTFLAG_ALTGR_DOWN;
  if (buttons & 1) f |= EVENTFLAG_LEFT_MOUSE_BUTTON;
  if (buttons & 2) f |= EVENTFLAG_RIGHT_MOUSE_BUTTON;
  if (buttons & 4) f |= EVENTFLAG_MIDDLE_MOUSE_BUTTON;
  return f;
}
// W3C code as USB HID usage (page 7) -> Windows virtual key code.
static int windowsKeyCode(uint32_t code) {
  if ((code >> 16) != 7) return 0;
  uint32_t u = code & 0xffff;
  if (u >= 0x04 && u <= 0x1d) return 'A' + int(u - 0x04);
  if (u >= 0x1e && u <= 0x26) return '1' + int(u - 0x1e);
  if (u == 0x27) return '0';
  if (u >= 0x3a && u <= 0x45) return 0x70 + int(u - 0x3a);  // F1..F12
  switch (u) {
    case 0x28: return 0x0D; case 0x29: return 0x1B; case 0x2a: return 0x08; case 0x2b: return 0x09; case 0x2c: return 0x20;
    case 0x2d: return 0xBD; case 0x2e: return 0xBB; case 0x2f: return 0xDB; case 0x30: return 0xDD; case 0x31: return 0xDC;
    case 0x33: return 0xBA; case 0x34: return 0xDE; case 0x35: return 0xC0; case 0x36: return 0xBC; case 0x37: return 0xBE;
    case 0x38: return 0xBF; case 0x39: return 0x14; case 0x49: return 0x2D; case 0x4a: return 0x24; case 0x4b: return 0x21;
    case 0x4c: return 0x2E; case 0x4d: return 0x23; case 0x4e: return 0x22; case 0x4f: return 0x27; case 0x50: return 0x25;
    case 0x51: return 0x28; case 0x52: return 0x26; case 0xe0: case 0xe4: return 0x11; case 0xe1: case 0xe5: return 0x10;
    case 0xe2: case 0xe6: return 0x12; case 0xe3: case 0xe7: return 0x5B;
    default: return 0;
  }
}
static void ack(Target* t, uint64_t seq, uint8_t verdict) { plat::surfaceSend(inputAckMsg(t->id, seq, verdict)); }

static void onInput(Inbound& m) {
  auto it = targets.find(m.target);
  if (it == targets.end()) return;  // the tab closed meanwhile; the shell closes it too
  Target* t = it->second;
  if (m.inputSeq <= t->lastInputSeq) hostFault("input_seq_order");
  // Aimed at the document the user saw; another document (a commit happened since, or a
  // restore is under way) never gets it (contract §11).
  if (!t->browser || m.documentGeneration != t->committedGen || t->pendingGen || t->restore != Target::Restore::None ||
      framesHeld(t)) {
    t->lastInputSeq = m.inputSeq;
    ++t->inputsDropped;
    ack(t, m.inputSeq, Dropped);
    return;
  }
  cef_browser_host_t* h = hostOf(t);
  cef::Held held{h ? &h->base : nullptr};
  if (!h) { t->lastInputSeq = m.inputSeq; ack(t, m.inputSeq, Dropped); return; }
  uint8_t verdict = Consumed;
  cef_mouse_event_t me{};
  me.x = int(std::floor(m.x256 / 256.0));
  me.y = int(std::floor(m.y256 / 256.0));
  switch (m.kind) {
    case Pointer: {
      me.modifiers = uint32_t(cefModifiers(m.modifiers, m.buttons));
      if (m.pointerKind == PMove || m.pointerKind == PEnter) h->send_mouse_move_event(h, &me, 0);
      else if (m.pointerKind == PLeave || m.pointerKind == PCancel) h->send_mouse_move_event(h, &me, 1);
      else {
        cef_mouse_button_type_t button = m.button == BRight ? MBT_RIGHT : m.button == BMiddle ? MBT_MIDDLE : MBT_LEFT;
        if (m.button == BBack || m.button == BForward) { verdict = NotConsumed; break; }
        h->send_mouse_click_event(h, &me, button, m.pointerKind == PUp, std::max<int>(1, m.clickCount));
      }
      break;
    }
    case Wheel: {
      me.modifiers = uint32_t(cefModifiers(m.modifiers)) | (m.precise ? EVENTFLAG_PRECISION_SCROLLING_DELTA : 0);
      double unit = m.deltaMode == 1 ? 40.0 : m.deltaMode == 2 ? double(t->config.height) : 1.0;
      // Wire deltas follow W3C (positive = scroll down/right); CEF's are the reverse.
      h->send_mouse_wheel_event(h, &me, -int(std::lround(m.dx256 / 256.0 * unit)), -int(std::lround(m.dy256 / 256.0 * unit)));
      break;
    }
    case Key: {
      cef_key_event_t k{};
      k.size = sizeof(k);
      k.modifiers = uint32_t(cefModifiers(m.modifiers)) | (m.keyKind == KRepeat ? EVENTFLAG_IS_REPEAT : 0);
      k.windows_key_code = windowsKeyCode(m.code);
      k.native_key_code = int(m.nativeCode);
      char16_t first = m.text.empty() ? plat::keyCharacter(int(m.nativeCode)) : m.text[0];
#if defined(__APPLE__)
      // CEF off-screen input does not run Cocoa's line-editing selectors.
      // Blink binds Home/End (also with Shift) to the same line operations.
      // Limit translation to a focused editable document outside composition.
      if (t->editable && !t->composing && (m.modifiers & 0x0e) == 8 &&
          (m.nativeCode == 123 || m.nativeCode == 124)) {
        const bool start = m.nativeCode == 123;
        k.modifiers &= ~EVENTFLAG_COMMAND_DOWN;
        k.windows_key_code = start ? 0x24 : 0x23;
        k.native_key_code = start ? 0x73 : 0x77;
        first = plat::keyCharacter(k.native_key_code);
      }
#endif
      k.character = first;
      k.unmodified_character = first;
      if (m.keyKind == KUp) {
        k.type = KEYEVENT_KEYUP;
        h->send_key_event(h, &k);
      } else {
        k.type = KEYEVENT_RAWKEYDOWN;
        h->send_key_event(h, &k);
#if defined(__APPLE__)
        // AppKit command-arrow function keys carry a private-use code point,
        // never a character to insert into an editable page.
        if ((m.modifiers & 8) && (m.nativeCode == 123 || m.nativeCode == 124)) break;
#endif
        for (char16_t unit : m.text) {
          cef_key_event_t c = k;
          c.type = KEYEVENT_CHAR;
          c.character = c.unmodified_character = unit;
          c.windows_key_code = unit;
          h->send_key_event(h, &c);
        }
      }
      break;
    }
    case Gesture:
      verdict = NotConsumed;  // pinch/rotate are the shell's (zoom); CEF OSR has no gesture input
      break;
    case ImeSetComposition: {
      std::vector<cef_composition_underline_t> lines;
      for (auto& u : m.underlines) {
        cef_composition_underline_t l{};
        l.size = sizeof(l);
        l.range = {uint32_t(u.start), uint32_t(u.end)};
        l.color = 0xff000000;
        l.background_color = 0;
        l.thick = u.style == 1;
        l.style = u.style == 2 ? CEF_CUS_DOT : CEF_CUS_SOLID;
        lines.push_back(l);
      }
      cef_string_t s = view(m.text);
      cef_range_t replacement = m.replacementStart < 0 ? cef_range_t{UINT32_MAX, UINT32_MAX}
                                                       : cef_range_t{uint32_t(m.replacementStart), uint32_t(m.replacementEnd)};
      cef_range_t selection{m.selectionStart, m.selectionEnd};
      h->ime_set_composition(h, &s, lines.size(), lines.data(), &replacement, &selection);
      t->composing = !m.text.empty();
      t->textDirty = true;
      scheduleLatest();
      break;
    }
    case ImeCommit: {
      cef_string_t s = view(m.text);
      cef_range_t replacement = m.replacementStart < 0 ? cef_range_t{UINT32_MAX, UINT32_MAX}
                                                       : cef_range_t{uint32_t(m.replacementStart), uint32_t(m.replacementEnd)};
      h->ime_commit_text(h, &s, &replacement, m.relativeCursor);
      t->composing = false;
      t->textDirty = true;
      scheduleLatest();
      break;
    }
    case ImeFinish:
      h->ime_finish_composing_text(h, m.keepSelection);
      t->composing = false; t->textDirty = true; scheduleLatest();
      break;
    case ImeCancel:
      h->ime_cancel_composition(h);
      t->composing = false; t->textDirty = true; scheduleLatest();
      break;
    case Drag:
      verdict = NotConsumed;  // DRAG is not offered (no drop payload schema yet, §13)
      break;
  }
  t->lastInputSeq = m.inputSeq;
  ack(t, m.inputSeq, verdict);
}

// Hidden when the newest `visibility` (or create's `visible`) says so, or the newest
// TARGET_CONFIG is not visible or occluded (contract §21.9 item 1); either one is enough.
static void setHidden(Target* t, bool hidden) {
  WITH_HOST(t, h) {
    if (!hidden && t->hidden) thaw(t);  // active before it is shown
    if (hidden != t->hidden) h->was_hidden(h, hidden);
    if (!hidden) h->invalidate(h, PET_VIEW);
  }
  bool changed = hidden != t->hidden;
  t->hidden = hidden;
  if (!hidden) reportZoom(t);
  if (changed) reportLife(t);
}
static bool configHidden(const Target* t) {
  return !t->hasConfig || !(t->config.flags & ConfigVisible) || (t->config.flags & ConfigOccluded);
}

// TARGET_CONFIG for a target whose `create` has not been read yet (the two channels have no
// order between them, §4): kept, bounded, and applied at the create.
static std::map<uint64_t, Inbound> earlyConfigs;  // the newest per target
static constexpr size_t MaxEarlyTargets = 64;
static std::set<uint64_t> usedTargets;  // target ids are never reused (§16)

static void onConfig(const Inbound& m) {
  auto it = targets.find(m.target);
  if (it == targets.end()) {
    if (usedTargets.count(m.target)) return;  // closed meanwhile
    if (earlyConfigs.size() >= MaxEarlyTargets && !earlyConfigs.count(m.target)) hostFault("early_configs");
    earlyConfigs[m.target] = m;
    return;
  }
  Target* t = it->second;
  if (t->hasConfig && m.configSeq != t->config.seq + 1) hostFault("config_seq");
  ViewConfig c{m.configSeq, m.logicalWidth, m.logicalHeight, m.scale120, m.configFlags, m.frameRate};
  bool resized = !t->hasConfig || c.width != t->config.width || c.height != t->config.height || c.scale != t->config.scale;
  bool hidden = !t->shown || !(c.flags & ConfigVisible) || (c.flags & ConfigOccluded);
  bool focusChanged = !t->hasConfig || (c.flags & ConfigFocused) != (t->config.flags & ConfigFocused);
  bool rateChanged = !t->hasConfig || c.rate != t->config.rate;
  t->config = c;
  t->hasConfig = true;
  t->configs.push_back(c);
  while (t->configs.size() > 8) t->configs.pop_front();
  WITH_HOST(t, h) {
    if (rateChanged) h->set_windowless_frame_rate(h, std::min<int>(120, c.rate));
    if (resized) { h->was_resized(h); h->notify_screen_info_changed(h); }
    if (!hidden && t->hidden) thaw(t);  // active before it is shown
    if (hidden != t->hidden) h->was_hidden(h, hidden);
    if (focusChanged) h->set_focus(h, (c.flags & ConfigFocused) != 0);
    if (!hidden) h->invalidate(h, PET_VIEW);
  }
  bool changed = hidden != t->hidden;
  t->hidden = hidden;
  if (!hidden) reportZoom(t);
  if (changed) reportLife(t);
}

static void onSurfaceMessage(Inbound& m) {
  switch (m.kind) {
    case Release: onRelease(m); break;
    case TargetConfig: onConfig(m); break;
    case BeginFrame: {
      auto it = targets.find(m.target);
      if (it != targets.end()) invalidate(it->second);  // only REPAINT ticks reach this host (no EXTERNAL_BEGIN_FRAME)
      break;
    }
    case Connected: hostFault("duplicate_connected"); break;
    default: onInput(m); break;
  }
}

// ---- Control commands ---------------------------------------------------------------------
static bool exactKeys(const Value& v, std::initializer_list<const char*> keys) {
  if (!v.isObject() || v.fields.size() != keys.size()) return false;
  for (const char* k : keys) if (!v.has(k)) return false;
  return true;
}
static bool idField(const Value& v, const char* key, uint64_t& out) {
  const Value* x = v.get(key);
  if (!x || !x->isNumber() || x->number < 1 || x->number > double(MaxId) || std::floor(x->number) != x->number) return false;
  out = uint64_t(x->number);
  return true;
}
static bool stringField(const Value& v, const char* key, std::string& out, size_t max) {
  const Value* x = v.get(key);
  if (!x || !x->isString() || x->text.size() > max) return false;
  out = x->text;
  return true;
}

static std::set<uint64_t> usedCommands;

static bool boolField(const Value& v, const char* key, bool& out) {
  const Value* x = v.get(key);
  if (!x || !x->isBool()) return false;
  out = x->boolean;
  return true;
}
// A navigation id (axio-control `nav`): an integer >= 0.
static bool countField(const Value& v, const char* key, uint64_t& out) {
  const Value* x = v.get(key);
  if (!x || !x->isNumber() || x->number < 0 || x->number > double(MaxId) || std::floor(x->number) != x->number) return false;
  out = uint64_t(x->number);
  return true;
}

static void createTarget(uint64_t id, uint64_t target, const std::string& url, const std::string& cause, uint64_t nav,
                         bool visible) {
  if (quitting || quitAsked) { completed(id, false, "exiting"); return; }
  if (targets.size() + creating.size() >= MaxTargets) { completed(id, false, "too_many_targets"); return; }
  auto* t = new Target();
  t->id = target;
  t->createCommand = id;
  t->shown = visible;
  targets[target] = t;
  creating.push_back(t);
  ++pendingCreates;
  // Its TARGET_CONFIG may have come first (§4): the newest one applies now.
  if (auto early = earlyConfigs.find(target); early != earlyConfigs.end()) {
    Inbound m = early->second;
    earlyConfigs.erase(early);
    onConfig(m);
  }
  cef_window_info_t wi{};
  wi.size = sizeof(wi);
  wi.windowless_rendering_enabled = 1;
  wi.shared_texture_enabled = plat::sharedTextures() ? 1 : 0;
  wi.external_begin_frame_enabled = 0;
  wi.runtime_style = CEF_RUNTIME_STYLE_ALLOY;
  cef_browser_settings_t settings{};
  settings.size = sizeof(settings);
  settings.windowless_frame_rate = 60;
  settings.background_color = 0xffffffff;
  std::u16string empty;
  cef_string_t u = view(empty);
  if (!cef::p_cef_browser_host_create_browser(&wi, client.retain(), &u, &settings, nullptr, nullptr)) {
    creating.pop_back();
    --pendingCreates;
    targets.erase(target);
    delete t;
    completed(id, false, "create_failed");
    return;
  }
  // The first navigation runs once the browser exists.
  struct Pending { uint64_t id, target, nav; std::string url, cause; };
  auto pending = std::make_shared<Pending>(Pending{id, target, nav, url, cause});
  auto attempt = std::make_shared<std::function<void(int)>>();
  *attempt = [pending, attempt](int tries) {
    auto it = targets.find(pending->target);
    if (it == targets.end()) { completed(pending->id, false, "closed"); return; }
    Target* t = it->second;
    if (!t->browser) {
      if (tries > 1000) { dropWaiting(t, "create_timeout"); completed(pending->id, false, "create_timeout"); return; }
      cef::postUI([attempt, tries] { (*attempt)(tries + 1); }, 5);
      return;
    }
    if (t->closing) {  // closed while CEF made it: the close wins, nothing loads
      dropWaiting(t, "closed");
      completed(pending->id, false, "closed");
      WITH_HOST(t, h) h->close_browser(h, 1);
      return;
    }
    navigate(t, pending->url, pending->cause, pending->id, pending->nav);
    // Then the commands that came meanwhile, in order (one may close the target: the rest
    // are answered `closed`).
    auto waiting = std::move(t->waiting);
    auto ids = std::move(t->waitingIds);
    t->waiting.clear();
    t->waitingIds.clear();
    for (size_t i = 0; i < waiting.size(); ++i) {
      auto again = targets.find(pending->target);
      if (again == targets.end() || again->second->closing) { completed(ids[i], false, "closed"); continue; }
      waiting[i](again->second);
    }
  };
  cef::postUI([attempt] { (*attempt)(0); });
}

static void closeAll() {
  for (auto& [tid, t] : targets) { t->closing = true; WITH_HOST(t, h) h->close_browser(h, 1); }
}

#ifdef AXIO_TEST_HOOKS
// Test builds: `test {do: {op, ...}}` (the supervisor sends it only to hosts whose hello says
// test_hooks). Answers and diagnostics go to <test dir>/results.jsonl, never on the channel.
static void testCommand(const Value& what) {
  if (!what.isObject()) hostFault("test_not_object");
  std::string op = what.str("op");
  uint64_t target = 0, rid = 0;
  if (const Value* r = what.get("rid"); r && r->isNumber() && r->number >= 0) rid = uint64_t(r->number);
  auto answer = [&](Value fields) {
    fields["rid"] = rid;
    fields["op"] = op;
    if (!init.testDir.empty()) testLog.emit(0, EventClass::Critical, json::write(fields));
  };
  Target* t = nullptr;
  if (const Value* tv = what.get("target"); tv && tv->isNumber()) {
    target = uint64_t(tv->number);
    auto it = targets.find(target);
    if (it != targets.end() && it->second->browser) t = it->second;
  }
  if (op == "stall") {
    uint64_t ms = 0;
    if (!idField(what, "ms", ms) || ms > 20000) hostFault("bad_ms");
    usleep(useconds_t(ms * 1000));  // the UI thread stops: heartbeats stop (I1 hang test)
    answer(json::object({{"ok", true}}));
    return;
  }
  if (op == "exit" || op == "abort") {  // the host ends without the shell asking (I1 tests)
    writer.drain(200);
    if (op == "abort") abort();
    _exit(3);
  }
  if (!t) { answer(json::object({{"ok", false}, {"error", "unknown_target"}})); return; }
  if (op == "eval") {
    // The value of the expression `js` in the main frame (the bench driver's format: a JSON
    // array holding the value, as a string).
    std::string js = what.str("js");
    thaw(t);
    Value params = json::object({{"expression", js}, {"returnByValue", true}, {"awaitPromise", true}});
    if (what.flag("gesture")) params["userGesture"] = true;  // as a click would (pop-up tests)
    lifeCall(t, "", "Runtime.evaluate", std::move(params), [rid](bool ok, const Value& v) {
      Value out = json::object({{"rid", rid}, {"op", "eval"}});
      const Value* result = v.get("result");
      const Value* exception = v.get("exceptionDetails");
      if (!ok || !result || !result->isObject() || exception) {
        out["ok"] = false;
        out["error"] = exception && exception->isObject() ? exception->str("text") : std::string("no_result");
      } else {
        const Value* value = result->get("value");
        out["ok"] = true;
        out["value"] = json::write(json::array({value ? *value : Value()}));
      }
      if (!init.testDir.empty()) testLog.emit(0, EventClass::Critical, json::write(out));
    });
  } else if (op == "run" || op == "load_internal") {
    // Script in the main frame, fire and forget / an internal crash or hang page.
    std::string code = what.str("code");
    if (code.size() > 65536) hostFault("bad_code");
    thaw(t);
    cef_frame_t* f = t->browser->get_main_frame(t->browser);
    cef::Held held{f ? &f->base : nullptr};
    if (!f) { answer(json::object({{"ok", false}, {"error", "no_frame"}})); return; }
    std::u16string c = json::toUtf16(code), u = u"axio-test";
    cef_string_t cs = view(c), us = view(u);
    if (op == "run") f->execute_java_script(f, &cs, &us, 0);
    else if (code == "chrome://crash" || code == "chrome://hang" || code == "chrome://gpucrash") f->load_url(f, &cs);
    answer(json::object({{"ok", true}}));
  } else if (op == "back" || op == "forward" || op == "stop") {
    // History is not in axio-control/1 yet: test builds only.
    // The page's own navigations as far as the shell knows (`nav` 0): no command names them.
    thaw(t);
    if (op == "back") t->browser->go_back(t->browser);
    else if (op == "forward") t->browser->go_forward(t->browser);
    else t->browser->stop_load(t->browser);
    answer(json::object({{"ok", true}}));
  } else if (op == "a11y") {
    bool enabled = false;
    if (!boolField(what, "enabled", enabled)) hostFault("bad_enabled");
    for (auto& [other, o] : targets)
      if (o != t && o->a11y && enabled) { o->a11y = false; o->mirror.disable(); WITH_HOST(o, oh) oh->set_accessibility_state(oh, STATE_DISABLED); }
    t->a11y = enabled;
    if (t->a11y) t->mirror.reset(); else t->mirror.disable();
    WITH_HOST(t, h) h->set_accessibility_state(h, t->a11y ? STATE_ENABLED : STATE_DISABLED);
    answer(json::object({{"ok", true}}));
  } else if (op == "a11y_ack") {
    uint64_t seq = 0;
    if (!idField(what, "seq", seq)) hostFault("bad_ack");
    if (t->mirror.ack(seq) == ax::Mirror::Ack::Released) axSchedule(t);
  } else {
    answer(json::object({{"ok", false}, {"error", "unknown_op"}}));
  }
}
#endif

// One line from the shell, axio-control/1 (native-engine `supervisor.rs` Command::encode):
// exactly the command's fields, each of its type. Anything else is a host fault: an honest
// shell never sends it.
static void command(std::string&& line) {
  Value v;
  if (!json::parse(line, v) || !v.isObject()) hostFault("not_json");
  std::string cmd;
  if (!stringField(v, "cmd", cmd, 32)) hostFault("no_cmd");
  uint64_t id = 0, target = 0, nav = 0;
  std::string url, cause;
  auto needId = [&] {
    if (!idField(v, "id", id)) hostFault("bad_id");
    if (!usedCommands.insert(id).second) hostFault("reused_id");
    if (usedCommands.size() > 100000) usedCommands.erase(usedCommands.begin());
  };
  auto needTarget = [&] {
    if (!idField(v, "target", target)) hostFault("bad_target");
  };
  // The open target, or none (closed meanwhile, or never created: answered where answered).
  auto open = [&]() -> Target* {
    auto it = targets.find(target);
    if (it == targets.end() || !it->second->browser || it->second->closing) return nullptr;
    return it->second;
  };
  auto needNav = [&] {
    if (!countField(v, "nav", nav)) hostFault("bad_nav");
  };
  // A target whose browser CEF is still making: its commands wait, in order, and run once it
  // exists (after the create's own navigation). Bounded: past the bound a command is refused.
  auto wait = [&](std::function<void(Target*)> run) -> bool {
    auto it = targets.find(target);
    if (it == targets.end() || it->second->browser || it->second->closing) return false;
    if (it->second->waiting.size() >= WaitingMax) { completed(id, false, "too_many_waiting"); return true; }
    it->second->waiting.push_back(std::move(run));
    it->second->waitingIds.push_back(id);
    return true;
  };
  auto needCause = [&] {
    if (!stringField(v, "cause", cause, 16) || (cause != "user" && cause != "agent" && cause != "restore")) hostFault("bad_cause");
  };
  if (cmd == "create") {
    if (!exactKeys(v, {"cmd", "id", "target", "url", "nav", "cause", "visible"})) hostFault("create_keys");
    needId();
    needTarget();
    if (!usedTargets.insert(target).second) hostFault("reused_target");  // never reused (§16)
    if (!stringField(v, "url", url, 4 * MaxUrl)) hostFault("bad_url_type");
    needNav();
    needCause();
    bool visible = false;
    if (!boolField(v, "visible", visible)) hostFault("bad_visible");
    if (!shellUrl(url)) { completed(id, false, url.size() > MaxUrl ? "url_too_long" : "bad_url"); return; }
    createTarget(id, target, url, cause, nav, visible);
  } else if (cmd == "navigate") {
    if (!exactKeys(v, {"cmd", "id", "target", "url", "nav", "cause"})) hostFault("navigate_keys");
    needId();
    needTarget();
    if (!stringField(v, "url", url, 4 * MaxUrl)) hostFault("bad_url_type");
    needNav();
    needCause();
    if (!shellUrl(url)) {
      completed(id, false, cause == "restore" ? "restore_unsupported" : url.size() > MaxUrl ? "url_too_long" : "bad_url");
      return;
    }
    auto run = [id, url, cause, nav](Target* t) { thaw(t); navigate(t, url, cause, id, nav); };
    Target* t = open();
    if (!t) { if (!wait(run)) completed(id, false, "unknown_target"); return; }
    run(t);
  } else if (cmd == "reload") {
    if (!exactKeys(v, {"cmd", "id", "target", "nav", "cause"})) hostFault("reload_keys");
    needId();
    needTarget();
    needNav();
    needCause();
    auto run = [id, cause, nav](Target* t) {
      thaw(t);
      if (cause == "restore") { navigate(t, t->committedUrl, cause, id, nav); return; }
      reloadTarget(t, cause, id, nav);
    };
    Target* t = open();
    if (!t) { if (!wait(run)) completed(id, false, "unknown_target"); return; }
    run(t);
  } else if (cmd == "page_zoom") {
    needTarget();
    uint64_t gen = 0;
    std::string op;
    if (!exactKeys(v, {"cmd", "target", "gen", "op"}) || !idField(v, "gen", gen) ||
        !stringField(v, "op", op, 5) || (op != "in" && op != "out" && op != "reset")) hostFault("bad_page_zoom");
    Target* t = open();
    if (!t || t->hidden || gen != t->committedGen || t->pendingGen || framesHeld(t)) return;
    auto* h = hostOf(t);
    AXIO_HOLD(h);
    const auto command = op == "in" ? CEF_ZOOM_COMMAND_IN : op == "out" ? CEF_ZOOM_COMMAND_OUT : CEF_ZOOM_COMMAND_RESET;
    if (h && h->can_zoom(h, command)) h->zoom(h, command);
    reportZoom(t);
  } else if (cmd == "page_edit") {
    needTarget();
    uint64_t gen = 0;
    std::string op;
    if (!exactKeys(v, {"cmd", "target", "gen", "op"}) || !idField(v, "gen", gen) ||
        !stringField(v, "op", op, 10) || (op != "copy" && op != "select_all")) hostFault("bad_page_edit");
    Target* t = open();
    if (!t || t->hidden || gen != t->committedGen) return;
    cef_frame_t* f = t->browser->get_focused_frame(t->browser);
    AXIO_HOLD(f);
    if (!f) return;
    if (op == "copy") f->copy(f); else f->select_all(f);
  } else if (cmd == "history") {
    // Back or Forward in the target's own session history (the shell's Back/Forward and
    // Cmd-[ / Cmd-]), as the WebKit host does: not answered, nothing happens at either end,
    // and the load it starts commits as the page's own navigation (`nav` 0).
    if (!exactKeys(v, {"cmd", "target", "op"})) hostFault("history_keys");
    needTarget();
    std::string op;
    if (!stringField(v, "op", op, 8) || (op != "back" && op != "forward")) hostFault("bad_history_op");
    if (!usedTargets.count(target)) hostFault("never_created_target");
    Target* t = open();
    if (!t) return;  // closing, or its browser not made yet: nothing to go back in
    thaw(t);
    if (op == "back") t->browser->go_back(t->browser);
    else t->browser->go_forward(t->browser);
  } else if (cmd == "close") {
    if (!exactKeys(v, {"cmd", "target"})) hostFault("close_keys");
    needTarget();
    Target* t = open();
    if (!t) {
      // A target whose browser does not exist yet closes when it does.
      auto it = targets.find(target);
      if (it != targets.end()) it->second->closing = true;
      return;
    }
    endAllNavs(t);
    t->closing = true;
    WITH_HOST(t, h) h->close_browser(h, 1);
  } else if (cmd == "visibility") {
    if (!exactKeys(v, {"cmd", "target", "visible"})) hostFault("visibility_keys");
    needTarget();
    bool visible = false;
    if (!boolField(v, "visible", visible)) hostFault("bad_visible");
    if (!usedTargets.count(target)) hostFault("never_created_target");  // a closed one is ignored
    auto it = targets.find(target);
    if (it == targets.end()) return;
    Target* t = it->second;
    t->shown = visible;
    setHidden(t, !visible || configHidden(t));
  } else if (cmd == "freeze") {
    // The shell's lifecycle decision (contract §21.9); answered with `lifecycle`.
    if (!exactKeys(v, {"cmd", "target", "frozen"})) hostFault("freeze_keys");
    needTarget();
    bool frozen = false;
    if (!boolField(v, "frozen", frozen)) hostFault("bad_frozen");
    if (!usedTargets.count(target)) hostFault("never_created_target");
    if (Target* t = open()) freezeAsked(t, frozen);
  } else if (cmd == "commit_ack" || cmd == "cover") {
    // Remote-layer mode only (§17a): a frames host has no host-side hold. Every field is
    // checked like any other command's (a generation >= 1, a boolean), then no effect.
    if (cmd == "commit_ack" ? !exactKeys(v, {"cmd", "target", "gen"}) : !exactKeys(v, {"cmd", "target", "on"}))
      hostFault("remote_layer_keys");
    needTarget();
    uint64_t gen = 0;
    bool on = false;
    if (cmd == "commit_ack" ? !idField(v, "gen", gen) : !boolField(v, "on", on)) hostFault("bad_remote_layer_field");
    if (!usedTargets.count(target)) hostFault("never_created_target");
  } else if (cmd == "answer") {
    // The only request this host sends is `new_window`. An answer to an id it never issued
    // ends the host; one to a request a commit or close already closed is ignored.
    if (!exactKeys(v, {"cmd", "target", "req", "allow"})) hostFault("answer_keys");
    needTarget();
    uint64_t req = 0;
    bool allow = false;
    if (!idField(v, "req", req) || !boolField(v, "allow", allow)) hostFault("bad_answer_field");
    if (!usedTargets.count(target)) hostFault("never_created_target");
    if (req > lastReq) hostFault("answer_to_nothing");
    auto it = targets.find(target);
    if (it != targets.end() && it->second->popupReq == req) it->second->popupReq = 0;
  } else if (cmd == "quit") {
    if (!exactKeys(v, {"cmd"})) hostFault("quit_keys");
    if (quitAsked) return;
    quitAsked = true;
    quitReason = "quit";
    for (auto& [tid, t] : targets) endAllNavs(t);
    closeAll();
    if (targets.empty() && pendingCreates == 0) { quitting = true; cef::p_cef_quit_message_loop(); }
#ifdef AXIO_TEST_HOOKS
  } else if (cmd == "test") {
    if (!exactKeys(v, {"cmd", "do"})) hostFault("test_keys");
    testCommand(*v.get("do"));
#endif
  } else {
    hostFault("unknown_cmd");
  }
}

// ---- Startup ------------------------------------------------------------------------------
static bool absolutePath(const std::string& p) { return !p.empty() && p[0] == '/' && p.size() <= 1024 && noControl(p); }

// Arguments come from the pin only (the shell fills in {profile}): `--profile <dir>`, and in
// test builds `--test-dir <dir>`, `--test-map-hosts`, `--test-mock-keychain`,
// `--test-first-paint-skip <n>`. Anything else refuses the start.
bool parseArguments(int argc, char** argv, std::string& error) {
  for (int i = 1; i < argc; ++i) {
    std::string a = argv[i];
    auto value = [&](std::string& out) {
      if (i + 1 >= argc) return false;
      out = argv[++i];
      return true;
    };
    std::string text;
    if (a == "--profile" && value(text) && absolutePath(text) && init.profile.empty()) {
      init.profile = text;
    } else if (TestHooks && a == "--test-dir" && value(text) && absolutePath(text)) {
      init.testDir = text;
    } else if (TestHooks && a == "--test-map-hosts") {
      init.mapHosts = true;
    } else if (TestHooks && a == "--test-mock-keychain") {
      init.mockKeychain = true;
    } else if (TestHooks && a == "--test-first-paint-skip" && value(text) && text.size() == 1 && text[0] >= '0' && text[0] <= '8') {
      init.firstPaintSkip = text[0] - '0';
    } else {
      error = "bad_argument: " + a.substr(0, 64);
      return false;
    }
  }
  if (init.profile.empty()) { error = "no_profile"; return false; }
  return true;
}

// The init line, exactly: {cmd: "init", token, identity, protocol: 1, surface: {token,
// service | fd}}. The surface's token and place go to the platform layer.
static bool readInit(int fd, std::string& token, std::string& surfaceToken, std::string& surfacePlace, std::string& error) {
  std::string line;
  if (!readLine(fd, line, 4096, 10000)) { error = "no_init"; return false; }
  Value v;
  if (!json::parse(line, v) || !v.isObject() || v.str("cmd") != "init") { error = "not_init"; return false; }
  std::fill(line.begin(), line.end(), '\0');
  if (!exactKeys(v, {"cmd", "token", "identity", "protocol", "surface"})) { error = "init_keys"; return false; }
  const Value* id = v.get("identity");
  if (!id->isNumber() || id->number < 1 || id->number > 4294967295.0 || std::floor(id->number) != id->number) {
    error = "bad_identity";
    return false;
  }
  init.identity = uint32_t(id->number);
  const Value* protocol = v.get("protocol");
  if (!protocol->isNumber() || protocol->number != 1) { error = "bad_protocol"; return false; }
  if (!stringField(v, "token", token, 64) || token.empty()) { error = "bad_token"; return false; }
  const Value* surface = v.get("surface");
  if (!surface->isObject() || surface->fields.size() != 2 || !stringField(*surface, "token", surfaceToken, 64)) {
    error = "bad_surface";
    return false;
  }
#ifdef __APPLE__
  if (!stringField(*surface, "service", surfacePlace, 127)) { error = "bad_surface_service"; return false; }
#else
  uint64_t fdNumber = 0;
  if (!idField(*surface, "fd", fdNumber) || fdNumber < 3 || fdNumber > 9) { error = "bad_surface_fd"; return false; }
  surfacePlace = std::to_string(fdNumber);
#endif
  return true;
}

#ifndef AXIO_BUILD_ID
#define AXIO_BUILD_ID "chromium-v2-dev"
#endif
static const char* buildId() { return TestHooks ? AXIO_BUILD_ID "-test" : AXIO_BUILD_ID; }

bool startHost(int control, std::string& error) {
  std::string token, surfaceToken, place;
  if (!readInit(control, token, surfaceToken, place, error)) return false;
  uint64_t offered = CapPopupSurfaces | CapIme;
  if (!plat::surfaceConnect(surfaceToken, place, offered, agreed, error)) return false;
  std::fill(surfaceToken.begin(), surfaceToken.end(), '\0');  // the token is not kept
  if (TestHooks && !init.testDir.empty()) {
    int fd = open((init.testDir + "/results.jsonl").c_str(), O_WRONLY | O_CREAT | O_APPEND | O_NOFOLLOW | O_CLOEXEC, 0600);
    if (fd < 0) { error = "test_dir"; return false; }
    testLog.start(fd);
  }
  control_ = control;
  writer.start(control_);
  critical(0, "hello", json::object({{"token", token},
                                     {"pid", int(getpid())},
                                     {"protocol", 1},
                                     {"engine", "chromium"},
                                     {"build_id", buildId()},
                                     {"test_hooks", TestHooks},
                                     {"restore_full", true},
                                     {"presentation", "frames"}}));
  std::fill(token.begin(), token.end(), '\0');
  fprintf(stderr, "AXIO_CEF2 hello %s cef %s platform %s buffers %s capabilities %llu\n", buildId(), CEF_VERSION, plat::name(),
          plat::bufferPath().c_str(), (unsigned long long)agreed);
  return true;
}

// The host ends after a failure it cannot go on from: the shell is told why (`fatal`).
static void fatalEnd(int status, const std::string& reason, double within) {
  noteFailure(status);
  critical(0, "fatal", json::object({{"reason", reason.substr(0, 256)}}));
  plat::armExitWatchdog(within, status, strdup(reason.c_str()));  // the watchdog outlives `reason`
  quitting = true;
  cef::postUI([reason] { if (quitReason.empty()) quitReason = reason; cef::p_cef_quit_message_loop(); });
}

// Called once CEF's context exists: from here on commands and surface messages can run.
static void startChannels() {
  ControlReader* reader = new ControlReader();
  reader->start(control_,
                [](std::string&& line) {
                  // Seen here, not on the UI thread: that thread may be the one a stopped
                  // zygote holds (plat::watchQuit). The command itself is checked there.
                  if (line == "{\"cmd\":\"quit\"}") plat::watchQuit();
                  auto shared = std::make_shared<std::string>(std::move(line));
                  cef::postUI([shared] { command(std::move(*shared)); });
                },
                [](const char* reason) {
                  fprintf(stderr, "AXIO_CEF2 control_end %s\n", reason);
                  if (strcmp(reason, "eof") != 0) { fatalEnd(65, std::string("control: ") + reason, 0.5); return; }
                  // The shell is gone: end, bounded.
                  plat::watchQuit();
                  plat::armExitWatchdog(5, 0, "control_eof");
                  quitting = true;
                  cef::postUI([] { if (quitReason.empty()) quitReason = "control_end"; cef::p_cef_quit_message_loop(); });
                });
  plat::surfaceStart(
      [](Inbound&& m) {
        auto shared = std::make_shared<Inbound>(std::move(m));
        cef::postUI([shared] { onSurfaceMessage(*shared); });
      },
      [](const char* reason) {
        fprintf(stderr, "AXIO_CEF2 surface_failed %s\n", reason);
        fatalEnd(66, std::string("surface_failed: ") + reason, 3);
      });
  cef::postUI(heartbeat, 1000);
}

cef_app_t* browserApp() {
  configureHandlers();
  return &app.api;
}

const std::string& profile() { return init.profile; }
bool testHooks() { return TestHooks; }

int finish(int status) {
  if (status == 0) status = failureStatus;
  fprintf(stderr, "AXIO_CEF2 exited %s status %d dropped_log %llu\n", quitReason.empty() ? "loop_ended" : quitReason.c_str(),
          status, (unsigned long long)writer.droppedLog());
  writer.drain(1000);
  testLog.drain(1000);
  return status;
}

}  // namespace axio::v2
