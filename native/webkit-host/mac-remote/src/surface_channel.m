// axio_wk_host: the remote-layer surface channel (surface_channel.h, contract §17a.1).
//
// The host side of engine-surface-v2 over Mach, as crates/native-surface `mach.rs` lays it
// out: CONNECT to the shell's checked-in service with a reply port (MAKE_SEND), CONNECTED
// back with the shell's private port, every later message to that port, `msgh_id` =
// 0x41580000 | kind. Only messages whose audit trailer says the shell (this process's parent)
// are read; anything malformed from it ends this process (a broken shell sent it).
#import "surface_channel.h"
#import <mach/mach.h>
#import <servers/bootstrap.h>
#import <time.h>

_Static_assert(__LITTLE_ENDIAN__, "the wire is little-endian and is copied as is");

static const uint32_t kMagic = 0x32535841;  // "AXS2"
static const int32_t kMsgIdBase = 0x41580000;
enum {
  kConnect = 0x0001, kHeartbeat = 0x0002, kTextInput = 0x0021, kInputAck = 0x0022,
  kConnected = 0x8001, kRelease = 0x8010, kBeginFrame = 0x8011, kTargetConfig = 0x8012,
  kPointer = 0x8020, kWheel = 0x8021, kKey = 0x8022, kGesture = 0x8023,
  kImeSet = 0x8030, kImeCommit = 0x8031, kImeFinish = 0x8032, kImeCancel = 0x8033, kDrag = 0x8040,
};
static const uint64_t kCapIme = 8, kCapRemoteLayer = 128;
enum { kVerdictNotConsumed = 0, kVerdictConsumed = 1, kVerdictDropped = 2 };

static mach_port_t gShell = MACH_PORT_NULL;  // the service until CONNECTED, then the private port
static mach_port_t gReply = MACH_PORT_NULL;
static pid_t gShellPid;
static audit_token_t gShellAudit;  // the whole token CONNECTED came with: a recycled pid is not the shell
static BOOL gAuditPinned;
static BOOL gConfigured, gConnected;
static uint64_t gSeq, gBeat;
static AXWKEngine* gEngine;
static AXSurfaceSend gSend;
static AXSurfaceFatal gFatal;
static dispatch_source_t gSource, gBeatTimer;
static NSMutableDictionary<NSNumber*, NSDictionary*>* gPendingConfig;  // target -> newest TARGET_CONFIG not applied yet
static NSMutableDictionary<NSNumber*, NSNumber*>* gLastInput;          // target -> newest input_seq
static NSMutableDictionary<NSNumber*, NSNumber*>* gFocused;            // target -> focused flag applied
static NSMutableSet<NSNumber*>* gKnown;                                // targets the shell configured
static NSMutableDictionary* gStats;
static NSMutableArray* gAnswers;                                       // test: the last size answers

static uint64_t NowNs(void) { return clock_gettime_nsec_np(CLOCK_UPTIME_RAW); }
static void Count(NSString* key) { gStats[key] = @([gStats[key] unsignedLongLongValue] + 1); }

typedef struct { uint8_t b[4096]; size_t n; } AXWire;
static void P8(AXWire* w, uint8_t v) { w->b[w->n++] = v; }
static void P16(AXWire* w, uint16_t v) { memcpy(w->b + w->n, &v, 2); w->n += 2; }
static void P32(AXWire* w, uint32_t v) { memcpy(w->b + w->n, &v, 4); w->n += 4; }
static void P64(AXWire* w, uint64_t v) { memcpy(w->b + w->n, &v, 8); w->n += 8; }
static void Zero(AXWire* w, size_t n) { memset(w->b + w->n, 0, n); w->n += n; }

typedef struct { const uint8_t* p; size_t n, at; } AXRead;
static uint8_t G8(AXRead* r) { return r->at + 1 <= r->n ? r->p[r->at++] : 0; }
static uint16_t G16(AXRead* r) { uint16_t v = 0; if (r->at + 2 <= r->n) memcpy(&v, r->p + r->at, 2); r->at += 2; return v; }
static uint32_t G32(AXRead* r) { uint32_t v = 0; if (r->at + 4 <= r->n) memcpy(&v, r->p + r->at, 4); r->at += 4; return v; }
static uint64_t G64(AXRead* r) { uint64_t v = 0; if (r->at + 8 <= r->n) memcpy(&v, r->p + r->at, 8); r->at += 8; return v; }

// One wire message to the shell, with at most one port (CONNECT's reply port).
static BOOL SendWire(uint16_t kind, const AXWire* body, mach_port_t port, mach_msg_type_name_t disposition) {
  uint8_t buffer[sizeof(mach_msg_header_t) + sizeof(mach_msg_body_t) + sizeof(mach_msg_port_descriptor_t) + 16 + sizeof body->b + 4]
      __attribute__((aligned(8)));
  memset(buffer, 0, sizeof buffer);
  size_t at = sizeof(mach_msg_header_t);
  BOOL complex = port != MACH_PORT_NULL;
  if (complex) {
    mach_msg_body_t count = {.msgh_descriptor_count = 1};
    memcpy(buffer + at, &count, sizeof count);
    at += sizeof count;
    mach_msg_port_descriptor_t d;
    memset(&d, 0, sizeof d);
    d.name = port;
    d.disposition = disposition;
    d.type = MACH_MSG_PORT_DESCRIPTOR;
    memcpy(buffer + at, &d, sizeof d);
    at += sizeof d;
  }
  uint32_t magic = kMagic;
  uint16_t length = (uint16_t)body->n;
  uint64_t seq = ++gSeq;
  memcpy(buffer + at, &magic, 4);
  memcpy(buffer + at + 4, &kind, 2);
  memcpy(buffer + at + 6, &length, 2);
  memcpy(buffer + at + 8, &seq, 8);
  memcpy(buffer + at + 16, body->b, body->n);
  size_t size = (at + 16 + body->n + 3) & ~(size_t)3;
  mach_msg_header_t header = {
      .msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, 0) | (complex ? MACH_MSGH_BITS_COMPLEX : 0),
      .msgh_size = (mach_msg_size_t)size,
      .msgh_remote_port = gShell,
      .msgh_local_port = MACH_PORT_NULL,
      .msgh_voucher_port = MACH_PORT_NULL,
      .msgh_id = kMsgIdBase | kind,
  };
  memcpy(buffer, &header, sizeof header);
  // A shell that stopped reading fails the send after a second: this host then ends.
  kern_return_t kr = mach_msg((mach_msg_header_t*)buffer, MACH_SEND_MSG | MACH_SEND_TIMEOUT, (mach_msg_size_t)size, 0, MACH_PORT_NULL, 1000, MACH_PORT_NULL);
  if (kr == MACH_SEND_TIMED_OUT) mach_msg_destroy((mach_msg_header_t*)buffer);
  return kr == KERN_SUCCESS;
}

static void Send(uint16_t kind, const AXWire* body) {
  if (!SendWire(kind, body, MACH_PORT_NULL, 0)) gFatal(@"surface_send_failed");
}

static BOOL HexToken(NSString* hex, uint8_t out[32]) {
  if (![hex isKindOfClass:NSString.class] || hex.length != 64) return NO;
  for (NSUInteger i = 0; i < 32; i++) {
    unsigned value = 0;
    for (NSUInteger j = 0; j < 2; j++) {
      unichar ch = [hex characterAtIndex:i * 2 + j];
      int digit = ch >= '0' && ch <= '9' ? ch - '0' : ch >= 'a' && ch <= 'f' ? ch - 'a' + 10 : -1;
      if (digit < 0) return NO;
      value = value * 16 + (unsigned)digit;
    }
    out[i] = (uint8_t)value;
  }
  return YES;
}

NSString* AXSurfaceConnect(NSDictionary* surface, pid_t shell) {
  NSString* service = [surface[@"service"] isKindOfClass:NSString.class] ? surface[@"service"] : nil;
  uint8_t token[32];
  if (surface.count != 2 || ![service hasPrefix:@"dev.axiosozo.surface2."] || service.length > 128 || !HexToken(surface[@"token"], token))
    return @"surface_bad_init";
  gShellPid = shell;
  if (bootstrap_look_up(bootstrap_port, service.UTF8String, &gShell) != KERN_SUCCESS) return @"surface_no_service";
  if (mach_port_allocate(mach_task_self(), MACH_PORT_RIGHT_RECEIVE, &gReply) != KERN_SUCCESS) return @"surface_no_port";
  mach_port_limits_t limits = {.mpl_qlimit = 1024};
  mach_port_set_attributes(mach_task_self(), gReply, MACH_PORT_LIMITS_INFO, (mach_port_info_t)&limits, MACH_PORT_LIMITS_INFO_COUNT);
  AXWire w = {.n = 0};
  memcpy(w.b, token, 32);
  w.n = 32;
  P32(&w, (uint32_t)getpid());
  P16(&w, 2);
  P16(&w, 0);
  P64(&w, kCapRemoteLayer | kCapIme);
  if (!SendWire(kConnect, &w, gReply, MACH_MSG_TYPE_MAKE_SEND)) return @"surface_connect_failed";
  gConfigured = YES;
  gStats = [NSMutableDictionary new];
  gAnswers = [NSMutableArray new];
  gPendingConfig = [NSMutableDictionary new];
  gLastInput = [NSMutableDictionary new];
  gFocused = [NSMutableDictionary new];
  gKnown = [NSMutableSet new];
  return nil;
}

BOOL AXSurfaceConfigured(void) { return gConfigured; }

// ---- size (§17a.1 item 1) ----

// Applies the newest TARGET_CONFIG of a target that exists: its size, then its focus. The
// answer (`layer_config` on axio-control/1) goes out once WebKit presented at that size, so
// the shell never shows the layer larger than what was drawn (it grows its clip only then).
static void ApplyConfig(uint64_t target) {
  NSDictionary* c = gPendingConfig[@(target)];
  if (!c || ![gEngine hasTarget:target]) return;
  [gPendingConfig removeObjectForKey:@(target)];
  double w = [c[@"w"] doubleValue], h = [c[@"h"] doubleValue];
  NSSize now = [gEngine sizeOfTarget:target];
  BOOL resized = fabs(now.width - w) >= 0.5 || fabs(now.height - h) >= 0.5;
  if (resized) [gEngine handle:@{@"cmd": @"resize", @"target": @(target), @"w": @(w), @"h": @(h)}];
  // The answer names this config's size, read now: a later config may resize the view
  // before WebKit presents this one (review M2.5, `a_size_answer_names_the_size_of_its_own_config`).
  NSSize size = [gEngine sizeOfTarget:target];
  BOOL focused = [c[@"focused"] boolValue];
  if (!gFocused[@(target)] || [gFocused[@(target)] boolValue] != focused) {
    gFocused[@(target)] = @(focused);
    [gEngine handle:@{@"cmd": @"focus", @"target": @(target), @"focused": @(focused)}];
  }
  uint32_t seq = [c[@"seq"] unsignedIntValue];
  double scale = [c[@"scale_120"] doubleValue] / 120.0;
  uint64_t received = [c[@"at"] unsignedLongLongValue];
  dispatch_block_t answer = ^{
    if (![gEngine hasTarget:target]) return;
    double ms = (double)(NowNs() - received) / 1e6;
    Count(@"configs_answered");
    if (gAnswers.count >= 64) [gAnswers removeObjectAtIndex:0];
    [gAnswers addObject:@{@"target": @(target), @"seq": @(seq), @"w": @(size.width), @"h": @(size.height), @"resized": @(resized), @"ms": @(ms)}];
    gSend(@"layer_config", @{@"target": @(target), @"config_seq": @(seq), @"w": @(size.width), @"h": @(size.height), @"scale": @(scale)});
  };
  if (resized && [gEngine targetVisible:target]) [gEngine afterPresentation:target run:answer];
  else answer();
}

void AXSurfaceTargetReady(uint64_t target) {
  if (gConfigured) ApplyConfig(target);
}

void AXSurfaceTargetClosed(uint64_t target) {
  if (!gConfigured) return;
  [gPendingConfig removeObjectForKey:@(target)];
  [gFocused removeObjectForKey:@(target)];
  [gKnown removeObject:@(target)];
}

NSPoint AXSurfacePlaceOrigin(AXWKEngine* engine, uint64_t target, double x, double y) {
  return NSMakePoint(x, y - [engine sizeOfTarget:target].height);
}

// ---- input (§17a.1 item 3) ----

static void Ack(uint64_t target, uint64_t seq, uint8_t verdict) {
  AXWire w = {.n = 0};
  P64(&w, target);
  P64(&w, seq);
  P8(&w, verdict);
  Zero(&w, 7);
  Send(kInputAck, &w);
}

static NSString* UTF16(AXRead* r, size_t units) {
  if (r->at + units * 2 > r->n) return nil;
  NSString* text = [[NSString alloc] initWithBytes:r->p + r->at length:units * 2 encoding:NSUTF16LittleEndianStringEncoding];
  r->at += units * 2;
  return text;
}

static size_t Pad8(size_t n) { return (n + 7) & ~(size_t)7; }

// One input message: its engine command, delivered only to the document it was aimed at.
static void Input(uint16_t kind, AXRead* r) {
  uint64_t target = G64(r), seq = G64(r), gen = G64(r);
  if (!target || !seq || !gen) { gFatal(@"surface_bad_input"); return; }
  if (seq <= [gLastInput[@(target)] unsignedLongLongValue]) { gFatal(@"surface_input_order"); return; }
  gLastInput[@(target)] = @(seq);
  NSMutableDictionary* c = [NSMutableDictionary new];
  NSString* skip = nil;  // acknowledged as not consumed, without reaching the page
  switch (kind) {
    case kPointer: {
      (void)G64(r);
      double x = (int32_t)G32(r) / 256.0, y = (int32_t)G32(r) / 256.0;
      uint32_t mods = G32(r);
      (void)G16(r); (void)G16(r); (void)G16(r);
      uint8_t what = G8(r), button = G8(r);
      (void)G8(r);
      uint8_t clicks = G8(r);
      c[@"cmd"] = @"mouse";
      c[@"x"] = @(x); c[@"y"] = @(y); c[@"mods"] = @(mods & 0xf); c[@"clicks"] = @(MIN(clicks, 3));
      c[@"button"] = button == 3 ? @"right" : @"left";
      if (what == 1 || what == 4) c[@"type"] = @"move";
      else if (what == 2) c[@"type"] = @"down";
      else if (what == 3) c[@"type"] = @"up";
      else skip = @"pointer_leave";  // leave, cancel
      if ((what == 2 || what == 3) && button != 1 && button != 3) skip = @"pointer_button";
      break;
    }
    case kWheel: {
      (void)G64(r);
      double x = (int32_t)G32(r) / 256.0, y = (int32_t)G32(r) / 256.0;
      double dx = (int32_t)G32(r) / 256.0, dy = (int32_t)G32(r) / 256.0;
      uint32_t mods = G32(r);
      uint8_t mode = G8(r);
      double unit = mode == 1 ? 40 : mode == 2 ? MAX([gEngine sizeOfTarget:target].height, 1) : 1;
      // W3C deltas (positive: towards the end of the page); a wheel event's are the other way.
      c[@"cmd"] = @"wheel";
      c[@"x"] = @(x); c[@"y"] = @(y); c[@"dx"] = @(-dx * unit); c[@"dy"] = @(-dy * unit); c[@"mods"] = @(mods & 0xf);
      break;
    }
    case kKey: {
      (void)G64(r);
      uint32_t mods = G32(r);
      (void)G32(r);
      uint32_t native = G32(r);
      uint8_t what = G8(r), length = G8(r);
      (void)G16(r);
      if (length > 4 || what < 1 || what > 3) { gFatal(@"surface_bad_key"); return; }
      NSString* text = UTF16(r, length) ?: @"";
      c[@"cmd"] = @"key";
      c[@"type"] = what == 2 ? @"up" : @"down";
      c[@"repeat"] = @(what == 3);
      c[@"keycode"] = @(native & 0xffff);
      c[@"chars"] = text;
      c[@"mods"] = @(mods & 0xf);
      break;
    }
    case kImeSet: {
      (void)G32(r); (void)G32(r);
      uint16_t length = G16(r), start = G16(r), end = G16(r);
      uint8_t underlines = G8(r);
      (void)G8(r);
      if (length > 1024 || underlines > 16 || r->n != 40 + Pad8((size_t)length * 2) + 8 * (size_t)underlines) { gFatal(@"surface_bad_ime"); return; }
      NSString* text = UTF16(r, length) ?: @"";
      c[@"cmd"] = @"ime"; c[@"op"] = @"set"; c[@"text"] = text;
      c[@"sel_start"] = @(start); c[@"sel_len"] = @(end > start ? end - start : 0);
      break;
    }
    case kImeCommit: {
      (void)G32(r); (void)G32(r); (void)G32(r);
      uint16_t length = G16(r);
      (void)G16(r);
      if (length < 1 || length > 1024 || r->n != 40 + Pad8((size_t)length * 2)) { gFatal(@"surface_bad_ime"); return; }
      c[@"cmd"] = @"ime"; c[@"op"] = @"commit"; c[@"text"] = UTF16(r, length) ?: @"";
      break;
    }
    case kImeFinish:
      // The composition stays as typed (NSTextInputClient `unmarkText`).
      c[@"cmd"] = @"ime"; c[@"op"] = @"cancel";
      break;
    case kImeCancel: {
      // Discarded: emptied first, then unmarked.
      NSString* first = [gEngine deliverInput:@{@"cmd": @"ime", @"op": @"set", @"text": @""} target:target gen:gen];
      if (first) { Count([@"dropped_" stringByAppendingString:first]); Ack(target, seq, kVerdictDropped); return; }
      c[@"cmd"] = @"ime"; c[@"op"] = @"cancel";
      break;
    }
    default:  // GESTURE, DRAG: capabilities this host does not offer
      skip = @"not_offered";
  }
  if (skip) { Count([@"skipped_" stringByAppendingString:skip]); Ack(target, seq, kVerdictNotConsumed); return; }
  NSString* refused = [gEngine deliverInput:c target:target gen:gen];
  if (refused) {
    Count([@"dropped_" stringByAppendingString:refused]);
    Ack(target, seq, kVerdictDropped);
  } else {
    Count(@"delivered");
    Ack(target, seq, kVerdictConsumed);
  }
}

// ---- text input (§11 over this channel) ----

void AXSurfaceTextInput(NSDictionary* f) {
  if (!gConnected) return;
  uint64_t target = AXU64(f, @"target"), gen = AXU64(f, @"gen");
  if (!target || !gen || ![gKnown containsObject:@(target)]) return;
  BOOL editable = [f[@"editable"] boolValue];
  NSString* mode = AXStr(f, @"mode");
  uint8_t code = !editable ? 0 : [mode isEqualToString:@"password"] ? 2 : 1;
  AXWire w = {.n = 0};
  P64(&w, target);
  P64(&w, gen);
  P64(&w, [gLastInput[@(target)] unsignedLongLongValue]);
  double values[4] = {AXDbl(f, @"x", 0), AXDbl(f, @"y", 0), AXDbl(f, @"w", 0), AXDbl(f, @"h", 0)};
  for (int i = 0; i < 4; i++) P32(&w, (uint32_t)(int32_t)(editable && isfinite(values[i]) ? MIN(MAX(round(values[i]), i < 2 ? -16384 : 0), 16384) : 0));
  P8(&w, code);
  P8(&w, editable && [f[@"composing"] boolValue] ? 1 : 0);
  Zero(&w, 6);
  Count(code == 2 ? @"text_input_password" : @"text_input");
  Send(kTextInput, &w);
}

// ---- receiving ----

static void OnMessage(uint16_t kind, AXRead* r, mach_port_t port) {
  if (kind == kConnected) {
    if (gConnected || r->n != 16 || port == MACH_PORT_NULL) { gFatal(@"surface_bad_connected"); return; }
    uint16_t major = G16(r);
    (void)G16(r); (void)G32(r);
    uint64_t caps = G64(r);
    if (major != 2 || !(caps & kCapRemoteLayer)) { gFatal(@"surface_wrong_presentation"); return; }
    mach_port_deallocate(mach_task_self(), gShell);
    gShell = port;
    gConnected = YES;
    Count(@"connected");
    gBeatTimer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, dispatch_get_main_queue());
    dispatch_source_set_timer(gBeatTimer, dispatch_time(DISPATCH_TIME_NOW, 0), 500 * NSEC_PER_MSEC, 50 * NSEC_PER_MSEC);
    dispatch_source_set_event_handler(gBeatTimer, ^{
      AXWire w = {.n = 0};
      P64(&w, ++gBeat);
      P64(&w, NowNs());
      Send(kHeartbeat, &w);
    });
    dispatch_resume(gBeatTimer);
    fprintf(stderr, "axio-wk surface connected caps=%llu at=%.3f\n", caps, AXNowMs());
    return;
  }
  if (port != MACH_PORT_NULL) mach_port_deallocate(mach_task_self(), port);
  if (!gConnected || port != MACH_PORT_NULL) { gFatal(@"surface_before_connected"); return; }
  size_t fixed = kind == kTargetConfig || kind == kImeFinish ? 32 : kind == kImeCancel ? 24
               : kind == kPointer || kind == kWheel || kind == kKey || kind == kGesture || kind == kDrag ? 56 : 0;
  if (fixed && r->n != fixed) { gFatal(@"surface_bad_body_length"); return; }
  switch (kind) {
    case kTargetConfig: {
      uint64_t target = G64(r);
      uint32_t seq = G32(r), w = G32(r), h = G32(r), scale = G32(r);
      (void)G16(r);
      uint8_t flags = G8(r);
      if (!target || !seq || w < 1 || w > 16384 || h < 1 || h > 16384 || scale < 120 || scale > 960) { gFatal(@"surface_bad_config"); return; }
      Count(@"configs");
      [gKnown addObject:@(target)];
      gPendingConfig[@(target)] = @{@"seq": @(seq), @"w": @(w), @"h": @(h), @"scale_120": @(scale), @"focused": @((flags & 2) != 0), @"at": @(NowNs())};
      ApplyConfig(target);
      return;
    }
    case kPointer: case kWheel: case kKey: case kGesture: case kDrag:
    case kImeSet: case kImeCommit: case kImeFinish: case kImeCancel:
      if ((kind == kImeSet || kind == kImeCommit) && r->n < 40) { gFatal(@"surface_bad_body_length"); return; }
      Input(kind, r);
      return;
    case kRelease: case kBeginFrame:
      gFatal(@"frame_in_remote_layer");
      return;
    default:
      gFatal(@"surface_unknown_kind");
  }
}

static void Receive(void) {
  for (;;) {
    uint8_t buffer[8192] __attribute__((aligned(8)));
    mach_msg_header_t* header = (mach_msg_header_t*)buffer;
    kern_return_t kr = mach_msg(header, MACH_RCV_MSG | MACH_RCV_TIMEOUT | MACH_RCV_TRAILER_TYPE(MACH_MSG_TRAILER_FORMAT_0) | MACH_RCV_TRAILER_ELEMENTS(MACH_RCV_TRAILER_AUDIT),
                                0, sizeof buffer, gReply, 0, MACH_PORT_NULL);
    if (kr == MACH_RCV_TIMED_OUT) return;
    if (kr == MACH_RCV_TOO_LARGE) { Count(@"too_large"); continue; }  // destroyed by the kernel
    if (kr != KERN_SUCCESS) { gFatal(@"surface_receive_failed"); return; }
    size_t size = header->msgh_size, trailerAt = (size + 3) & ~(size_t)3;
    mach_msg_audit_trailer_t trailer;
    if (size < sizeof *header || trailerAt + sizeof trailer > sizeof buffer) { mach_msg_destroy(header); Count(@"bad_size"); continue; }
    memcpy(&trailer, buffer + trailerAt, sizeof trailer);
    if (trailer.msgh_trailer_type != MACH_MSG_TRAILER_FORMAT_0 || trailer.msgh_trailer_size < sizeof trailer ||
        (pid_t)trailer.msgh_audit.val[5] != gShellPid || (gAuditPinned && memcmp(&trailer.msgh_audit, &gShellAudit, sizeof gShellAudit))) {
      mach_msg_destroy(header);
      Count(@"wrong_sender");
      continue;
    }
    // From the shell: every malformation from here on is fatal.
    if (header->msgh_remote_port != MACH_PORT_NULL || header->msgh_voucher_port != MACH_PORT_NULL) {
      mach_msg_destroy(header);
      gFatal(@"surface_unexpected_right");
      return;
    }
    size_t at = sizeof *header;
    mach_port_t port = MACH_PORT_NULL;
    if (header->msgh_bits & MACH_MSGH_BITS_COMPLEX) {
      mach_msg_body_t count;
      mach_msg_port_descriptor_t d;
      if (size < at + sizeof count + sizeof d) { mach_msg_destroy(header); gFatal(@"surface_bad_size"); return; }
      memcpy(&count, buffer + at, sizeof count);
      at += sizeof count;
      memcpy(&d, buffer + at, sizeof d);
      at += sizeof d;
      if (count.msgh_descriptor_count != 1 || d.type != MACH_MSG_PORT_DESCRIPTOR || d.disposition != MACH_MSG_TYPE_MOVE_SEND || !MACH_PORT_VALID(d.name)) {
        mach_msg_destroy(header);
        gFatal(@"surface_bad_descriptor");
        return;
      }
      port = d.name;
    }
    AXRead wire = {buffer + at, size - at, 0};
    uint32_t magic = G32(&wire);
    uint16_t kind = G16(&wire), length = G16(&wire);
    uint64_t seq = G64(&wire);
    if (size < at + 16 || magic != kMagic || !(kind & 0x8000) || !seq || 16 + (size_t)length > wire.n || wire.n - 16 - length >= 4 ||
        header->msgh_id != (kMsgIdBase | kind)) {
      mach_msg_destroy(header);
      gFatal(@"surface_bad_message");
      return;
    }
    AXRead body = {buffer + at + 16, length, 0};
    if (kind == kConnected && !gAuditPinned) { gShellAudit = trailer.msgh_audit; gAuditPinned = YES; }
    OnMessage(kind, &body, port);
  }
}

void AXSurfaceStart(AXWKEngine* engine, AXSurfaceSend send, AXSurfaceFatal fatal) {
  if (!gConfigured) return;
  gEngine = engine;
  gSend = send;
  gFatal = fatal;
  gSource = dispatch_source_create(DISPATCH_SOURCE_TYPE_MACH_RECV, gReply, 0, dispatch_get_main_queue());
  dispatch_source_set_event_handler(gSource, ^{ Receive(); });
  dispatch_resume(gSource);
}

NSDictionary* AXSurfaceStats(void) {
  NSMutableDictionary* out = [gStats mutableCopy] ?: [NSMutableDictionary new];
  out[@"configured"] = @(gConfigured);
  out[@"connected"] = @(gConnected);
  out[@"heartbeats"] = @(gBeat);
  out[@"answers"] = [gAnswers copy] ?: @[];
  return out;
}
