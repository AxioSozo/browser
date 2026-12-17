#import "wk_engine.h"
#import <objc/message.h>
#import <objc/runtime.h>
#import <time.h>

double AXNowMs(void) { return clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / 1e6; }

static BOOL IsBool(id v) { return [v isKindOfClass:NSNumber.class] && CFGetTypeID((__bridge CFTypeRef)v) == CFBooleanGetTypeID(); }
NSString* AXStr(NSDictionary* d, NSString* key) { id v = d[key]; return [v isKindOfClass:NSString.class] ? v : nil; }
NSNumber* AXNum(NSDictionary* d, NSString* key) {
  id v = d[key];
  if (![v isKindOfClass:NSNumber.class] || IsBool(v)) return nil;
  return isfinite([v doubleValue]) ? v : nil;
}
BOOL AXBoolField(NSDictionary* d, NSString* key, BOOL fallback) { id v = d[key]; return IsBool(v) ? [v boolValue] : fallback; }
double AXDbl(NSDictionary* d, NSString* key, double fallback) { NSNumber* n = AXNum(d, key); return n ? n.doubleValue : fallback; }
uint64_t AXU64(NSDictionary* d, NSString* key) {
  NSNumber* n = AXNum(d, key);
  if (!n) return 0;
  double x = n.doubleValue;
  return (x >= 1 && x <= 9007199254740992.0 && floor(x) == x) ? (uint64_t)x : 0;
}

// ---- private WebKit selectors: looked up at run time, each use recorded ----
static NSMutableOrderedSet<NSString*>* gUsed;
static NSMutableOrderedSet<NSString*>* gMissing;
static BOOL Has(id object, NSString* name) {
  static dispatch_once_t once;
  dispatch_once(&once, ^{ gUsed = [NSMutableOrderedSet new]; gMissing = [NSMutableOrderedSet new]; });
  BOOL found = [object respondsToSelector:NSSelectorFromString(name)];
  [(found ? gUsed : gMissing) addObject:name];
  return found;
}
// The address of the document the main frame has committed (private, WKWebViewPrivate.h).
// `WKWebView.URL` is not that: from `loadRequest:` until the load starts it is the address
// the shell asked for, so a document the page committed meanwhile would be reported under
// the shell's address (review M1, finding 1). The helper refuses to start without this
// property (PrivateSelfTest); nil here gives an empty address, which the shell refuses
// for that tab (`commit_url_not_allowed`).
static NSURL* CommittedURL(WKWebView* web) {
  if (!Has(web, @"_committedURL")) return nil;
  id url = ((id (*)(id, SEL))objc_msgSend)(web, NSSelectorFromString(@"_committedURL"));
  return [url isKindOfClass:NSURL.class] ? url : nil;
}
// The main-frame navigation a navigation action belongs to (private, WKNavigationActionPrivate.h):
// for the shell's own load and its redirects it is the WKNavigation `loadRequest:` returned.
static WKNavigation* MainFrameNavigation(WKNavigationAction* action) {
  if (!Has(action, @"_mainFrameNavigation")) return nil;
  id navigation = ((id (*)(id, SEL))objc_msgSend)(action, NSSelectorFromString(@"_mainFrameNavigation"));
  return [navigation isKindOfClass:WKNavigation.class] ? navigation : nil;
}

static int PidOf(id object, NSString* name) {
  if (!Has(object, name)) return 0;
  return ((int (*)(id, SEL))objc_msgSend)(object, NSSelectorFromString(name));
}

// ---- the lifecycle rule (contract §21.9) ----
// The shell decides: it sends `freeze` for a hidden target it wants frozen, and this host
// freezes it with WebKit's own page suspension (`_suspendPage:`, the back-forward cache's:
// the page gets `pagehide` with persisted; its timers, animations, workers and loads stop;
// WebSockets close and peer connections stop; the document and its state stay) or refuses
// with why (`lifecycle` with `refused`). Because that suspension ends connections and
// requests, a target with any of them is never frozen here: it stays in the background,
// where WebKit throttles a hidden page itself. Any resource load in flight counts (`request`,
// from WebKit's resource-load delegate). The private names are checked at start (wk_host.m,
// PrivateSelfTest); without any of them this host never freezes and says so
// (`freezable: false`).
static BOOL PlayingAudio(WKWebView* web) {
  if (!Has(web, @"_isPlayingAudio")) return YES;  // cannot tell: as if it played (never reached: checked at start)
  return ((BOOL (*)(id, SEL))objc_msgSend)(web, NSSelectorFromString(@"_isPlayingAudio"));
}
static BOOL CapturingDisplay(WKWebView* web) {
  if (!Has(web, @"_displayCaptureState")) return YES;
  return ((NSInteger (*)(id, SEL))objc_msgSend)(web, NSSelectorFromString(@"_displayCaptureState")) != 0;
}
// What the page has open that the suspension would end and WebKit does not tell: a page-world
// script in every frame (it has to wrap the page's own constructors) that reports, per frame,
// whether it has an open WebSocket, EventSource or RTCPeerConnection, a request in flight
// (fetch until its body is read or the response is gone, XMLHttpRequest until `loadend`), or a
// worker (whose own connections nobody can see). Only changes are sent, as three 0/1 flags.
// The page can see and change it: a page can only keep itself in the background with it, or
// lose its own connections; it learns nothing (the flags are its own).
static NSString* const kTracker =
    @"(() => {\n"
    "  'use strict';\n"
    "  let handler;\n"
    "  try { handler = window.webkit.messageHandlers.axioLife; } catch (e) { return; }\n"
    "  if (!handler) return;\n"
    "  const post = handler.postMessage.bind(handler);\n"
    "  const then = Promise.prototype.then;\n"
    "  const listen = EventTarget.prototype.addEventListener;\n"
    "  const later = queueMicrotask.bind(window);\n"
    "  const id = Array.from(crypto.getRandomValues(new Uint32Array(4)), (x) => x.toString(36)).join('');\n"
    "  const live = new Set(), kind = new WeakMap(), ended = new WeakSet(), bodies = new WeakMap();\n"
    "  let requests = 0, last = '0,0,0', queued = false;\n"
    "  const sync = () => {\n"
    "    queued = false;\n"
    "    let c = 0, w = 0;\n"
    "    for (const ref of live) {\n"
    "      const o = ref.deref();\n"
    "      let open = !!o && !ended.has(o);\n"
    "      if (open && 'connectionState' in o) open = o.connectionState !== 'closed' && o.connectionState !== 'failed' && o.signalingState !== 'closed';\n"
    "      else if (open && typeof o.readyState === 'number') open = o.readyState < 2;\n"
    "      if (!open) { live.delete(ref); continue; }\n"
    "      if (kind.get(o) === 'w') w++; else c++;\n"
    "    }\n"
    "    const a = [c ? 1 : 0, requests > 0 ? 1 : 0, w ? 1 : 0], k = a.join();\n"
    "    if (k === last) return;\n"
    "    last = k;\n"
    "    try { post({id, a}); } catch (e) {}\n"
    "  };\n"
    "  const schedule = () => { if (!queued) { queued = true; later(sync); } };\n"
    "  const gone = new FinalizationRegistry((done) => { if (done) done(); schedule(); });\n"
    "  const wrap = (name, events, k) => {\n"
    "    const C = window[name];\n"
    "    if (typeof C !== 'function') return null;\n"
    "    const P = new Proxy(C, { construct(T, args, N) {\n"
    "      const o = Reflect.construct(T, args, N);\n"
    "      live.add(new WeakRef(o));\n"
    "      kind.set(o, k);\n"
    "      gone.register(o, null);\n"
    "      for (const e of events) listen.call(o, e, schedule);\n"
    "      schedule();\n"
    "      return o;\n"
    "    } });\n"
    "    try { Object.defineProperty(window, name, {value: P, writable: true, configurable: true, enumerable: false}); } catch (e) {}\n"
    "    return C;\n"
    "  };\n"
    "  const end = (C, method) => {\n"
    "    const f = C && C.prototype[method];\n"
    "    if (typeof f === 'function') C.prototype[method] = function () { ended.add(this); schedule(); return f.apply(this, arguments); };\n"
    "  };\n"
    "  wrap('WebSocket', ['open', 'close', 'error'], 'c');\n"
    "  wrap('EventSource', ['open', 'error'], 'c');\n"
    "  end(wrap('RTCPeerConnection', ['connectionstatechange', 'signalingstatechange'], 'c'), 'close');\n"
    "  end(wrap('Worker', ['error'], 'w'), 'terminate');\n"
    "  wrap('SharedWorker', [], 'w');\n"
    "  const request = () => {\n"
    "    let open = true;\n"
    "    requests++;\n"
    "    schedule();\n"
    "    return () => { if (open) { open = false; requests--; schedule(); } };\n"
    "  };\n"
    "  const fetchFn = window.fetch;\n"
    "  if (typeof fetchFn === 'function') {\n"
    "    window.fetch = function fetch() {\n"
    "      const p = fetchFn.apply(this, arguments);\n"
    "      const done = request();\n"
    "      then.call(p, (r) => {\n"
    "        if (!r || !r.body) { done(); return; }\n"
    "        bodies.set(r, done);\n"
    "        gone.register(r, done);\n"
    "      }, done);\n"
    "      return p;\n"
    "    };\n"
    "  }\n"
    "  if (typeof Response === 'function') {\n"
    "    for (const m of ['text', 'json', 'arrayBuffer', 'blob', 'formData', 'bytes']) {\n"
    "      const f = Response.prototype[m];\n"
    "      if (typeof f !== 'function') continue;\n"
    "      Response.prototype[m] = function () {\n"
    "        const p = f.apply(this, arguments);\n"
    "        const done = bodies.get(this);\n"
    "        if (done) { bodies.delete(this); then.call(p, done, done); }\n"
    "        return p;\n"
    "      };\n"
    "    }\n"
    "  }\n"
    "  const X = window.XMLHttpRequest;\n"
    "  if (typeof X === 'function') {\n"
    "    const send = X.prototype.send;\n"
    "    X.prototype.send = function () {\n"
    "      const done = request();\n"
    "      listen.call(this, 'loadend', done);\n"
    "      try { return send.apply(this, arguments); } catch (e) { done(); throw e; }\n"
    "    };\n"
    "  }\n"
    "  listen.call(window, 'pagehide', (e) => { if (!e.persisted) { last = '0,0,0'; try { post({id, a: [0, 0, 0]}); } catch (x) {} } }, true);\n"
    "  listen.call(window, 'pageshow', (e) => { if (e.persisted) { last = ''; schedule(); } }, true);\n"
    "})();\n";

// AppKit's asynchronous text input protocol (private; WKWebView implements it).
@protocol AXAsyncTextInput
- (void)selectedRangeWithCompletionHandler:(void (^)(NSRange selected))handler;
- (void)firstRectForCharacterRange:(NSRange)range completionHandler:(void (^)(NSRect rect, NSRange actual))handler;
@end

// _WKRenderingProgressEvents (WKWebViewPrivate.h)
enum { kFirstVisuallyNonEmptyLayout = 1 << 1, kFirstPaint = 1 << 6, kFirstMeaningfulPaint = 1 << 8 };

// The longest address the shell takes (contract §7.4 rule 7, in UTF-16 units like NSString).
static const NSUInteger kMaxAddress = 8192;

static const NSTimeInterval kLatestInterval = 0.016;  // latest-state events: at most one per frame

@interface AXTarget : NSObject
@property uint64_t ident;
@property WKWebView* web;
@property uint64_t gen;             // document generation: +1 on every commit
@property BOOL visible, focused, pressed, observing;
@property BOOL rightPressed, composing;   // input in progress: the shell ends it on a route change
@property NSMutableIndexSet* keysDown;    // key codes whose down the page got
@property WKNavigation* shellNav;   // the navigation the shell asked for, if still running
@property uint64_t shellNavId;
@property NSURLRequest* shellRequest;  // the shell's `navigate`, for a retry after a page cancelled it
@property BOOL shellReload;            // the shell's navigation is its `reload`
@property BOOL shellAllowed, shellStarted;  // the shell's navigation passed its policy check; it started
@property int shellRetries;
@property BOOL stateRestorePending;  // created from session state: the first commit is the shell's
@property BOOL pageRestorePending;   // `initiator: page`: the first commit that is not the blank document
@property BOOL hasRestoreScroll;
@property BOOL reportStateRestore;  // session state restores the scroll position itself: report where it ended
@property double restoreX, restoreY;
@property NSURL* committedURL;
@property int promptsThisDocument;
@property NSMutableDictionary<NSString*, NSNumber*>* noticeCounts;  // per document
@property uint64_t iconGeneration;
@property(copy) NSString* deferredPaint;  // layout/finish arrived while the document was suspended
@property BOOL paintReported;       // first_paint sent for `gen`
@property BOOL held;                // the tree is off screen: from a commit until the shell's commit_ack for `gen`
@property BOOL covered;             // the shell's cover is over this target (its `cover` command); YES until it says otherwise
@property double heldAt, shownAt;   // test: when the tree of `gen` went off, and when it came back
@property NSMutableDictionary<NSString*, NSDictionary*>* pendingLatest;
@property NSMutableDictionary<NSString*, NSNumber*>* latestSentAt;
@property BOOL latestFlushScheduled;
@property NSMutableSet<NSString*>* pendingPermissionKinds;
@property int pendingDownloads;
// The lifecycle rule (contract §21.9).
@property BOOL pageSuspended;       // `_suspendPage:` sent and no `_resumePage:` since (WebKit's own
                                    // flag is not readable: `_isSuspended` is the process throttler's)
@property BOOL contentLost;         // its content process ended while suspended: WebKit keeps such a
                                    // page suspended for good and raises on every load (WebPageProxy)
@property NSMutableDictionary<NSString*, NSArray<NSNumber*>*>* frameActivity;  // tracker frame id -> [connection, request, worker]
@property BOOL activityOverflow;    // more frames reported than kept: counted as a connection
@property NSMutableDictionary<NSNumber*, NSNumber*>* loads;  // load id -> frame id: resource loads WebKit has sent and not completed (its
                                    // resource-load delegate: the page cannot fake or hide them)
@property BOOL loadsOverflow;       // more in flight than kept: counted as a request
@property BOOL pruning;             // a look at the frame tree is on its way (-pruneLoads:)
@property BOOL freezeWaiting;       // a freeze waits for it
@property BOOL watchingLoads;       // the next look is scheduled (-watchLoads:)
@property uint64_t pruneGen;
@property uint64_t prunes, pruned, pruneTimeouts;  // counters for tests: frame-tree looks, loads dropped, no answer
@property BOOL connectionWas, requestWas;           // the tracker's flags at the last look
@property double connectionEndedAt, requestEndedAt; // when they ended (kLingerMs)
@property NSString* lastLife;       // the last lifecycle event sent, to send changes only
@property NSString* lastRefused;    // test: the last refusal
@property uint64_t suspends, resumes, suspendRefused;  // counters for tests
@property uint64_t lateResumes;     // resumed by the host for a reason that came late (tests)
@end
@implementation AXTarget
@end

@interface AXWKEngine () <WKNavigationDelegate, WKUIDelegate, WKDownloadDelegate, WKScriptMessageHandler>
@end

@implementation AXWKEngine {
  id<AXPlacement> _placement;
  AXEmit _emit;
  WKWebsiteDataStore* _store;
  NSMutableDictionary<NSNumber*, AXTarget*>* _targets;
  NSMutableDictionary<NSNumber*, void (^)(BOOL)>* _permissions;            // request id -> answer
  NSMutableDictionary<NSNumber*, void (^)(NSURL*)>* _downloadDecisions;    // download id -> destination
  NSMapTable<WKDownload*, NSNumber*>* _downloadIds;
  NSMapTable<WKDownload*, AXTarget*>* _downloadTargets;
  NSMutableDictionary<NSNumber*, NSString*>* _downloadNames;              // download id -> suggested name
  uint64_t _nextId;
  uint64_t _heldCongested, _refusedCongested, _inputDroppedHeld;
}

- (instancetype)initWithPlacement:(id<AXPlacement>)placement emit:(AXEmit)emit identity:(NSString*)identity {
  if (!(self = [super init])) return nil;
  _placement = placement;
  _emit = [emit copy];
  _targets = [NSMutableDictionary new];
  _permissions = [NSMutableDictionary new];
  _downloadDecisions = [NSMutableDictionary new];
  _downloadIds = [NSMapTable strongToStrongObjectsMapTable];
  _downloadTargets = [NSMapTable strongToStrongObjectsMapTable];
  _downloadNames = [NSMutableDictionary new];
  NSUUID* uuid = identity ? [[NSUUID alloc] initWithUUIDString:identity] : nil;
  // One data store per identity and never the default store (I2). nil = in memory.
  _store = uuid ? [WKWebsiteDataStore dataStoreForIdentifier:uuid] : [WKWebsiteDataStore nonPersistentDataStore];
  return self;
}

- (NSArray<NSString*>*)privateAPIUsed { return gUsed.array ?: @[]; }
- (NSArray<NSString*>*)privateAPIMissing { return gMissing.array ?: @[]; }
- (WKWebView*)viewForTarget:(uint64_t)target { return _targets[@(target)].web; }

- (AXTarget*)targetFor:(WKWebView*)web {
  for (AXTarget* t in _targets.objectEnumerator) if (t.web == web) return t;
  return nil;
}

- (void)emit:(NSString*)name target:(AXTarget*)t fields:(NSDictionary*)fields {
  NSMutableDictionary* all = [NSMutableDictionary dictionaryWithDictionary:fields ?: @{}];
  if (t) { all[@"target"] = @(t.ident); all[@"gen"] = @(t.gen); }
  _emit(name, all);
}

// Latest-state events (title, same-document URL, security, text input): only the newest
// matters, so a page that changes them in a loop costs one event per frame, not one per
// change. They carry the generation; the shell drops one for another document.
- (void)emitLatest:(NSString*)name target:(AXTarget*)t fields:(NSDictionary*)fields {
  NSMutableDictionary* all = [NSMutableDictionary dictionaryWithDictionary:fields ?: @{}];
  all[@"target"] = @(t.ident);
  all[@"gen"] = @(t.gen);
  double now = AXNowMs() / 1000, last = t.latestSentAt[name].doubleValue;
  if (now - last >= kLatestInterval && !t.pendingLatest[name] && ![self isCongested]) {
    t.latestSentAt[name] = @(now);
    _emit(name, all);
    return;
  }
  t.pendingLatest[name] = all;
  [self flushLatestSoon:t];
}

- (void)flushLatestSoon:(AXTarget*)t {
  if (t.latestFlushScheduled) return;
  t.latestFlushScheduled = YES;
  __weak AXTarget* weak = t;
  dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(kLatestInterval * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
    AXTarget* strong = weak;
    if (!strong) return;
    strong.latestFlushScheduled = NO;
    if (!strong.pendingLatest.count) return;
    // The shell reads slowly on purpose. While the writer is behind, the newest value of
    // each kind stays here (one per kind and target) and nothing piles up in the pipe.
    if ([self isCongested]) { self->_heldCongested += 1; [self flushLatestSoon:strong]; return; }
    NSDictionary* pending = [strong.pendingLatest copy];
    [strong.pendingLatest removeAllObjects];
    double at = AXNowMs() / 1000;
    for (NSString* key in pending) {
      if ([pending[key][@"gen"] unsignedLongLongValue] != strong.gen) continue;  // of a document that is gone
      strong.latestSentAt[key] = @(at);
      self->_emit(key, pending[key]);
    }
  });
}

- (BOOL)isCongested { return self.congested && self.congested(); }
- (NSDictionary*)pressure { return @{@"held_while_congested": @(_heldCongested), @"refused_while_congested": @(_refusedCongested), @"input_dropped_held": @(_inputDroppedHeld)}; }

// The host-side hold and the window rule (contract §17a, review 2). One place decides both.
- (void)applyHold:(AXTarget*)t {
  [_placement setTarget:t.ident view:t.web published:!t.held];
  [_placement setTarget:t.ident view:t.web windowsAllowed:t.visible && !t.covered && !t.held];
}

// Input is for the document the user saw. From a commit until the shell acknowledged it, what
// arrives was aimed at the document before: dropped.
- (BOOL)dropInput:(AXTarget*)t {
  if (!t.held) { [_placement activeTarget:t.ident]; return NO; }
  _inputDroppedHeld += 1;
  return YES;
}

// A notice: something the page tried and this host refused by itself (a dialog, a new
// window, a file picker, a scheme it may not open). Latest-state with a count, so a page
// that tries in a loop costs one event per frame.
- (void)emitNotice:(NSString*)name target:(AXTarget*)t fields:(NSDictionary*)fields {
  NSMutableDictionary* all = [NSMutableDictionary dictionaryWithDictionary:fields ?: @{}];
  uint64_t count = t.noticeCounts[name].unsignedLongLongValue + 1;
  t.noticeCounts[name] = @(count);
  all[@"count"] = @(count);
  [self emitLatest:name target:t fields:all];
}

- (void)complete:(uint64_t)rid error:(NSString*)error result:(NSDictionary*)result {
  if (!rid) return;
  NSMutableDictionary* fields = [NSMutableDictionary dictionaryWithDictionary:result ?: @{}];
  fields[@"id"] = @(rid);
  fields[@"ok"] = error == nil ? @YES : @NO;
  if (error) fields[@"error"] = error;
  _emit(@"completed", fields);
}

// ---- the lifecycle rule (contract §21.9) ----

// A connection or a page request (fetch, XHR) that ended while the target was hidden holds it
// this long more: a page that reconnects or polls asks again within it (recheck 2, finding 5).
// One that ended while shown does not (the page had its chance), nor do resource loads.
static const double kLingerMs = 30000;

// What keeps the target running (contract §21.9, the awake reasons this host sees).
- (NSArray<NSString*>*)awake:(AXTarget*)t {
  NSMutableArray* r = [NSMutableArray new];
  if (PlayingAudio(t.web)) [r addObject:@"audio"];
  if (t.web.cameraCaptureState != WKMediaCaptureStateNone || t.web.microphoneCaptureState != WKMediaCaptureStateNone ||
      CapturingDisplay(t.web))
    [r addObject:@"capture"];
  BOOL connection = t.activityOverflow, request = NO;
  for (NSArray<NSNumber*>* a in t.frameActivity.objectEnumerator) {
    connection |= a[0].boolValue || a[2].boolValue;
    request |= a[1].boolValue;
  }
  double now = AXNowMs();
  if (connection) t.connectionWas = YES;
  else if (t.connectionWas) { t.connectionWas = NO; t.connectionEndedAt = t.visible ? 0 : now; }
  if (request) t.requestWas = YES;
  else if (t.requestWas) { t.requestWas = NO; t.requestEndedAt = t.visible ? 0 : now; }
  connection |= t.connectionEndedAt > 0 && now - t.connectionEndedAt < kLingerMs;
  request |= t.requestEndedAt > 0 && now - t.requestEndedAt < kLingerMs;
  for (WKDownload* d in _downloadTargets) if ([_downloadTargets objectForKey:d] == t) request = YES;  // a running download
  // Any resource still loading (an image too): suspension would end it. Counted by the
  // resource-load delegate (fetch and XHR by the tracker, which sees an abort; a removed
  // frame's loads are dropped before a freeze, -freeze:). No bound: a load that takes long
  // holds as long.
  request |= t.loads.count > 0 || t.loadsOverflow;
  if (connection) [r addObject:@"connection"];
  if (request) [r addObject:@"request"];
  if (t.pendingPermissionKinds.count || t.pendingDownloads) [r addObject:@"question"];
  if (t.web.isLoading || t.shellNav) [r addObject:@"loading"];
  return r;
}

// The target's state for the shell: on every change, and in answer to each `freeze`.
- (void)reportLife:(AXTarget*)t refused:(NSString*)refused {
  if (!t.gen || !self.reportsLifecycle) return;  // nothing committed yet: reported from the first commit on
  [self watchLoads:t];
  // A page whose process ended while suspended runs nothing, but it is no freeze the shell can
  // undo (`freezable: false`): reported as background, with no reasons.
  BOOL frozen = t.pageSuspended && !t.contentLost;
  NSArray* awake = t.pageSuspended ? @[] : [self awake:t];
  NSString* state = frozen ? @"frozen" : t.visible ? @"running" : @"background";
  BOOL freezable = !self.freezeUnsupported && !t.contentLost;
  NSString* line = [NSString stringWithFormat:@"%llu %@ %@ %d", t.gen, state, [awake componentsJoinedByString:@","], freezable];
  if (!refused && [line isEqualToString:t.lastLife]) return;
  t.lastLife = line;
  if (refused) t.lastRefused = refused;
  NSMutableDictionary* f = [@{@"state": state, @"awake": awake, @"freezable": freezable ? @YES : @NO} mutableCopy];
  if (refused) f[@"refused"] = refused;
  [self emit:@"lifecycle" target:t fields:f];
}

// The shell's `freeze`: suspended when nothing keeps the target running, else refused.
- (void)freeze:(AXTarget*)t {
  if (t.visible) { [self reportLife:t refused:@"not_hidden"]; return; }
  if (self.freezeUnsupported || t.contentLost || !self.reportsLifecycle) { [self reportLife:t refused:@"unsupported"]; return; }
  if (t.pageSuspended) { t.lastLife = nil; [self reportLife:t refused:nil]; return; }
  // A frame the page removed while it loaded never completes its loads in the delegate: they
  // are dropped first (-pruneLoads:).
  if (t.loads.count && !t.loadsOverflow && [t.web respondsToSelector:NSSelectorFromString(@"_frames:")]) {
    t.freezeWaiting = YES;
    [self pruneLoads:t];
    return;
  }
  [self decideFreeze:t];
}

// Loads of frames that are gone: WebKit's frame tree (private `_frames:`, asynchronous) lists
// the frames that are; a load of another frame is dropped (a frame the page removed while it
// loaded never completes its loads in the delegate). Without the name, or without an answer
// in 1 s, they hold: fail closed. Then a waiting freeze is decided, or the change reported.
- (void)pruneLoads:(AXTarget*)t {
  SEL frames = NSSelectorFromString(@"_frames:");
  if (t.pruning || ![t.web respondsToSelector:frames]) return;
  t.pruning = YES;
  uint64_t gen = ++t.pruneGen;
  __weak AXTarget* weak = t;
  __weak typeof(self) me = self;
  void (^done)(NSSet<NSNumber*>*) = ^(NSSet<NSNumber*>* live) {
    AXTarget* s = weak;
    if (!s || !s.pruning || s.pruneGen != gen) return;
    s.pruning = NO;
    s.prunes += 1;
    if (!live) s.pruneTimeouts += 1;
    if (live && !s.pageSuspended)
      for (NSNumber* load in s.loads.allKeys) {
        NSNumber* frame = s.loads[load];
        if (frame.unsignedLongLongValue && ![live containsObject:frame]) { [s.loads removeObjectForKey:load]; s.pruned += 1; }
      }
    if (!s.loads.count) s.loadsOverflow = NO;
    if (s.freezeWaiting) { s.freezeWaiting = NO; [me decideFreeze:s]; }
    else [me reportLife:s refused:nil];
  };
  ((void (*)(id, SEL, id))objc_msgSend)(t.web, frames, ^(id root) {
    NSMutableSet<NSNumber*>* live = [NSMutableSet new];
    NSMutableArray* todo = root ? [NSMutableArray arrayWithObject:root] : [NSMutableArray new];
    while (todo.count && live.count < 4096) {
      id node = todo.lastObject;
      [todo removeLastObject];
      @try {
        id frameInfo = [node valueForKey:@"info"];
        [live addObject:FrameIDOf([frameInfo valueForKey:@"_handle"])];
        NSArray* children = [node valueForKey:@"childFrames"];
        if ([children isKindOfClass:NSArray.class]) [todo addObjectsFromArray:children];
      } @catch (NSException* e) {
        done(nil);
        return;
      }
    }
    done(live.count ? live : nil);
  });
  dispatch_after(dispatch_time(DISPATCH_TIME_NOW, NSEC_PER_SEC), dispatch_get_main_queue(), ^{ done(nil); });
}
// While a hidden target has loads, its frame tree is looked at every 2 s: the shell does not
// ask to freeze a target that reports `request`, so a removed frame's load would hold it.
- (void)watchLoads:(AXTarget*)t {
  if (t.watchingLoads || t.visible || t.pageSuspended || !t.loads.count || t.loadsOverflow) return;
  t.watchingLoads = YES;
  __weak AXTarget* weak = t;
  __weak typeof(self) me = self;
  dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC), dispatch_get_main_queue(), ^{
    AXTarget* s = weak;
    if (!s) return;
    s.watchingLoads = NO;
    if (!s.visible && !s.pageSuspended && s.loads.count && !s.contentLost) [me pruneLoads:s];
  });
}

- (void)decideFreeze:(AXTarget*)t {
  if (t.visible) { [self reportLife:t refused:@"not_hidden"]; return; }
  if (t.contentLost) { [self reportLife:t refused:@"unsupported"]; return; }
  if (t.pageSuspended) { t.lastLife = nil; [self reportLife:t refused:nil]; return; }
  // Every reason refuses here, a load too: WebKit's suspension would end it.
  if ([self awake:t].count) { [self reportLife:t refused:@"awake"]; return; }
  // WebKit marks the page suspended at once (WebPageProxy::suspend), whatever the web
  // process answers later; from here on it refuses most WKWebView calls until a resume.
  t.pageSuspended = YES;
  __weak AXTarget* weak = t;
  ((void (*)(id, SEL, id))objc_msgSend)(t.web, NSSelectorFromString(@"_suspendPage:"), ^(BOOL ok) {
    AXTarget* strong = weak;
    if (!strong) return;
    if (ok) strong.suspends += 1; else strong.suspendRefused += 1;
    fprintf(stderr, "axio-wk suspend target=%llu ok=%d\n", strong.ident, ok);
  });
  [self reportLife:t refused:nil];
}

// Before every WKWebView call WebKit refuses for a suspended page (it raises), and before the
// view is shown: the page is resumed in place (`pageshow` with persisted). The shell decides
// whether it is frozen again. NO: the page cannot run again (its process ended while it was
// suspended); the caller must not touch the view.
- (BOOL)wake:(AXTarget*)t {
  if (t.contentLost) return NO;
  if (!t.pageSuspended) return YES;
  t.pageSuspended = NO;  // WebKit clears its flag at once too (WebPageProxy::resume)
  t.resumes += 1;
  ((void (*)(id, SEL, id))objc_msgSend)(t.web, NSSelectorFromString(@"_resumePage:"), ^(BOOL ok) {});
  if (t.deferredPaint) {
    NSString* signal = t.deferredPaint;
    t.deferredPaint = nil;
    [self afterPresentation:t generation:t.gen signal:signal];
  }
  [self reportLife:t refused:nil];
  return YES;
}

// The tracker's flags of one frame (kTracker). Anything malformed is dropped.
- (void)userContentController:(WKUserContentController*)controller didReceiveScriptMessage:(WKScriptMessage*)message {
  AXTarget* t = [self targetFor:message.webView];
  NSDictionary* body = [message.body isKindOfClass:NSDictionary.class] ? message.body : nil;
  if ([message.name isEqualToString:@"axioPageMenu"]) {
    NSString* link = AXStr(body, @"link");
    if (t.visible && !t.covered && !t.held && t.gen && link && link.length <= 8192) {
      [self emitLatest:@"page_menu" target:t fields:@{@"link": link, @"selection": @(AXBoolField(body, @"selection", NO)),
                                                        @"editable": @(AXBoolField(body, @"editable", NO))}];
    }
    return;
  }
  NSString* frame = AXStr(body, @"id");
  NSArray* a = [body[@"a"] isKindOfClass:NSArray.class] ? body[@"a"] : nil;
  if (!t || !frame.length || frame.length > 64 || a.count != 3) return;
  NSMutableArray<NSNumber*>* flags = [NSMutableArray new];
  BOOL any = NO;
  for (id v in a) {
    if (![v isKindOfClass:NSNumber.class]) return;
    BOOL on = [v doubleValue] != 0;
    any |= on;
    [flags addObject:@(on)];
  }
  if (!any) [t.frameActivity removeObjectForKey:frame];
  else if (t.frameActivity[frame] || t.frameActivity.count < 256) t.frameActivity[frame] = flags;
  else t.activityOverflow = YES;
  [self lifeChanged:t];
}

// A reason that comes after the freeze was answered (a tracker message or a load that was on
// its way): the host resumes the page by itself and reports what holds it (recheck 2,
// finding 4). The shell keeps it background and asks again later.
- (void)lifeChanged:(AXTarget*)t {
  if (t.pageSuspended && !t.contentLost && [self awake:t].count) {
    fprintf(stderr, "axio-wk late reason target=%llu: resumed\n", t.ident);
    t.lateResumes += 1;
    [self wake:t];
    return;
  }
  [self reportLife:t refused:nil];
}

// WebKit's resource-load delegate (private `_WKResourceLoadDelegate`): a load counts from its
// request until WebKit completes it, with or without an error (a cancelled one too). These are
// the network process's loads for this page, its frames and its workers; a load served from
// the memory cache never goes there and is over at once.
static NSNumber* LoadID(id info) {
  if (![info respondsToSelector:NSSelectorFromString(@"resourceLoadID")]) return nil;
  return @(((uint64_t (*)(id, SEL))objc_msgSend)(info, NSSelectorFromString(@"resourceLoadID")));
}

// The load's type (`_WKResourceLoadInfoResourceType`), -1 if unknown. Fetch and XHR are 5 and
// 12 in this WebKit (macOS 26, seen with a probe page: document 3, image 4); the tracker counts
// those, until the body is read, `loadend` or an abort, which never reaches this delegate.
static NSInteger LoadType(id info) {
  if (![info respondsToSelector:NSSelectorFromString(@"resourceType")]) return -1;
  return ((NSInteger (*)(id, SEL))objc_msgSend)(info, NSSelectorFromString(@"resourceType"));
}
static const NSInteger kLoadFetch = 5, kLoadXHR = 12;
// The frame a load is for (`_WKFrameHandle.frameID`), 0 if unknown.
static NSNumber* FrameIDOf(id handle) {
  if (!handle || ![handle respondsToSelector:NSSelectorFromString(@"frameID")]) return @0;
  return @(((uint64_t (*)(id, SEL))objc_msgSend)(handle, NSSelectorFromString(@"frameID")));
}
static NSNumber* LoadFrame(id info) {
  return [info respondsToSelector:NSSelectorFromString(@"frame")] ? FrameIDOf(((id (*)(id, SEL))objc_msgSend)(info, NSSelectorFromString(@"frame"))) : @0;
}

- (void)webView:(WKWebView*)web resourceLoad:(id)info didSendRequest:(NSURLRequest*)request {
  AXTarget* t = [self targetFor:web];
  NSNumber* load = LoadID(info);
  if (!t || !load) return;
  NSInteger type = LoadType(info);
  if (type == kLoadFetch || type == kLoadXHR) return;  // the tracker's (it sees an abort)
  if (t.loads.count < 4096) t.loads[load] = LoadFrame(info);
  else t.loadsOverflow = YES;
  [self lifeChanged:t];
}

- (void)webView:(WKWebView*)web resourceLoad:(id)info didCompleteWithError:(NSError*)error response:(NSURLResponse*)response {
  AXTarget* t = [self targetFor:web];
  NSNumber* load = LoadID(info);
  if (!t || !load) return;
  [t.loads removeObjectForKey:load];
  if (!t.loads.count) t.loadsOverflow = NO;
  [self reportLife:t refused:nil];
}

// ---- commands ----

static BOOL AllowedURL(NSURL* url) {
  NSString* scheme = url.scheme.lowercaseString;
  if ([scheme isEqualToString:@"about"]) return [url.absoluteString isEqualToString:@"about:blank"];
  return ([scheme isEqualToString:@"http"] || [scheme isEqualToString:@"https"]) && url.host.length;
}

- (void)handle:(NSDictionary*)c {
  if (![c isKindOfClass:NSDictionary.class]) return;
  NSString* cmd = AXStr(c, @"cmd");
  uint64_t rid = AXU64(c, @"id");
  AXTarget* t = _targets[@(AXU64(c, @"target"))];
  NSString* error = nil;
  NSMutableDictionary* result = [NSMutableDictionary new];
  if ([cmd isEqualToString:@"create"]) {
    error = [self create:c];
  } else if ([cmd isEqualToString:@"permission"]) {
    void (^answer)(BOOL) = _permissions[@(AXU64(c, @"req"))];
    if (!answer) error = @"unknown_request";
    else { [_permissions removeObjectForKey:@(AXU64(c, @"req"))]; answer(AXBoolField(c, @"grant", NO)); }
  } else if ([cmd isEqualToString:@"download"]) {
    void (^decide)(NSURL*) = _downloadDecisions[@(AXU64(c, @"dl"))];
    NSString* path = AXStr(c, @"path");
    if (!decide) error = @"unknown_download";
    else { [_downloadDecisions removeObjectForKey:@(AXU64(c, @"dl"))]; decide(path.isAbsolutePath ? [NSURL fileURLWithPath:path] : nil); }
  } else if ([cmd isEqualToString:@"answer"]) {
    // axio-control/1: one answer for a permission and for a download (their ids are one
    // series). An answer to a request that is already settled (timed out, its target closed)
    // changes nothing: the shell and this host may cross.
    NSNumber* req = @(AXU64(c, @"req"));
    BOOL allow = AXBoolField(c, @"allow", NO);
    void (^answer)(BOOL) = _permissions[req];
    void (^decide)(NSURL*) = _downloadDecisions[req];
    if (answer) {
      [_permissions removeObjectForKey:req];
      answer(allow);
    } else if (decide) {
      [_downloadDecisions removeObjectForKey:req];
      decide(allow ? [self downloadDestination:_downloadNames[req] request:req.unsignedLongLongValue] : nil);
    }
    [_downloadNames removeObjectForKey:req];
  } else if ([cmd isEqualToString:@"processes"]) {
    result[@"processes"] = [self processes];

  } else if (!t) {
    error = @"unknown_target";
  } else if ([cmd isEqualToString:@"navigate"]) {
    error = [self navigate:t command:c];
  } else if ([cmd isEqualToString:@"reload"]) {
    // The shell's reload (axio-control/1): a navigation of its own, with the shell's id, so
    // that its commit is paired with it like any other (Chromium review p1).
    t.pageRestorePending = t.stateRestorePending = NO;
    t.shellNavId = AXU64(c, @"nav");
    t.shellRequest = nil;
    t.shellReload = YES;
    t.shellAllowed = t.shellStarted = NO;
    t.shellRetries = 0;
    t.shellNav = ![self wake:t] ? nil : t.web.URL ? [t.web reload] : nil;
    if (!t.shellNav) { t.shellNavId = 0; error = t.contentLost ? @"content_lost" : @"nothing_to_reload"; }
    else [self watchShellNavigation:t];
  } else if ([cmd isEqualToString:@"resize"]) {
    double w = AXDbl(c, @"w", 0), h = AXDbl(c, @"h", 0);
    if (w < 1 || w > 16384 || h < 1 || h > 16384) error = @"bad_size";
    else [_placement resizeTarget:t.ident view:t.web size:NSMakeSize(w, h)];
  } else if ([cmd isEqualToString:@"place"]) {
    // The shell window moved: follow it. Lossy (only the newest matters), so no answer.
    double x = AXDbl(c, @"x", NAN), y = AXDbl(c, @"y", NAN);
    if (isfinite(x) && isfinite(y) && fabs(x) <= 1e6 && fabs(y) <= 1e6) [_placement moveTarget:t.ident view:t.web origin:NSMakePoint(x, y)];
    return;
  } else if ([cmd isEqualToString:@"show"] || [cmd isEqualToString:@"hide"]) {
    t.visible = [cmd isEqualToString:@"show"];
    // Shown: resumed before its view is back, so the first presentation is of the running page.
    if (t.visible) [self wake:t];
    [_placement setTarget:t.ident view:t.web visible:t.visible];
    [self applyHold:t];
    [self reportLife:t refused:nil];
  } else if ([cmd isEqualToString:@"freeze"]) {
    // The shell's lifecycle decision (axio-control/1 `freeze`, no id): answered with `lifecycle`.
    if (AXBoolField(c, @"frozen", NO)) [self freeze:t];
    else if ([self wake:t]) [self reportLife:t refused:nil];
    return;
  } else if ([cmd isEqualToString:@"commit_ack"]) {
    // The shell applied the commit of document `gen`: its cover and the new address are up.
    // Only now does that document's tree go on screen. An ack of an older document changes
    // nothing (a newer commit is on its way to the shell); of a document that does not exist
    // it is an error.
    uint64_t gen = AXU64(c, @"gen");
    if (!gen || gen > t.gen) error = @"bad_generation";
    else if (gen == t.gen && t.held) {
      t.held = NO;
      t.shownAt = AXNowMs();
      [self applyHold:t];
      fprintf(stderr, "axio-wk shown target=%llu gen=%llu at=%.3f\n", t.ident, t.gen, t.shownAt);
    }
  } else if ([cmd isEqualToString:@"cover"]) {
    // The shell put its cover over this target, or took it off. No window of this target
    // may be above a cover.
    t.covered = AXBoolField(c, @"on", YES);
    [self applyHold:t];
  } else if ([cmd isEqualToString:@"focus"]) {
    t.focused = AXBoolField(c, @"focused", NO);
    // Focus does not make the target active: switching tabs gives the new one focus while the
    // old one's page may still open a list (re-check 2, problem 1). Only input does (dropInput).
    [_placement setTarget:t.ident view:t.web focused:t.focused];
    [self reportTextInput:t];
  } else if ([cmd isEqualToString:@"mouse"]) {
    error = [self dropInput:t] ? @"held" : [self mouse:t command:c];
    if ([AXStr(c, @"type") isEqualToString:@"move"]) return;  // lossy: no answer
  } else if ([cmd isEqualToString:@"wheel"]) {
    if (![self dropInput:t]) [self wheel:t command:c];
    return;  // lossy
  } else if ([cmd isEqualToString:@"key"]) {
    error = [self dropInput:t] ? @"held" : [self key:t command:c];
  } else if ([cmd isEqualToString:@"ime"]) {
    error = [self dropInput:t] ? @"held" : [self ime:t command:c];
  } else if ([cmd isEqualToString:@"capture_state"]) {
    [self captureState:t request:rid];
    return;  // answered later
  } else if ([cmd isEqualToString:@"snapshot"]) {
    [self snapshot:t request:rid path:AXStr(c, @"path")];
    return;
  } else if ([cmd isEqualToString:@"close"]) {
    [self closeTarget:t];
  } else if ([cmd isEqualToString:@"inspect"]) {
    error = [self inspect:t command:c result:result];
  } else if ([cmd isEqualToString:@"page_zoom"]) {
    if (t.gen == AXU64(c, @"gen") && t.visible && !t.covered && !t.held) {
      NSString* op = AXStr(c, @"op");
      static const double steps[] = {0.25, 0.33, 0.5, 0.67, 0.75, 0.8, 0.9, 1, 1.1, 1.25, 1.5, 1.75, 2, 2.5, 3, 4, 5};
      const NSUInteger last = sizeof(steps) / sizeof(steps[0]) - 1;
      NSUInteger index = 0;
      while (index < last && steps[index] + 0.001 < t.web.pageZoom) ++index;
      if ([op isEqualToString:@"reset"]) t.web.pageZoom = 1;
      else if ([op isEqualToString:@"in"] && index < last) t.web.pageZoom = steps[index + 1];
      else if ([op isEqualToString:@"out"] && index > 0) t.web.pageZoom = steps[index - 1];
      [self reportZoom:t];
    }
  } else if ([cmd isEqualToString:@"page_edit"]) {
    if (t.gen == AXU64(c, @"gen") && t.visible && !t.covered && !t.held) {
      SEL action = [AXStr(c, @"op") isEqualToString:@"select_all"] ? @selector(selectAll:) : @selector(copy:);
      [t.web tryToPerform:action with:nil];
    }
  } else if ([cmd isEqualToString:@"history"]) {
    NSString* op = AXStr(c, @"op");
    if (![self wake:t]) error = @"content_lost";
    else if ([op isEqualToString:@"back"] && t.web.canGoBack) [t.web goBack];
    else if ([op isEqualToString:@"forward"] && t.web.canGoForward) [t.web goForward];
    else if ([op isEqualToString:@"reload"]) [t.web reload];
    else error = @"history_boundary";
#ifdef AXIO_TEST_HOOKS
  } else if ([cmd isEqualToString:@"hold_state"]) {
    NSData* data = [NSJSONSerialization dataWithJSONObject:@[@{@"gen": @(t.gen), @"held": @(t.held), @"covered": @(t.covered), @"visible": @(t.visible),
                                                               @"suspended": @(t.pageSuspended), @"awake": [self awake:t], @"refused": t.lastRefused ?: @"", @"content_lost": @(t.contentLost),
                                                               @"suspends": @(t.suspends), @"resumes": @(t.resumes), @"suspend_refused": @(t.suspendRefused),
                                                               @"late_resumes": @(t.lateResumes), @"loads": @(t.loads.count),
                                                               @"loads_frames": [[NSSet setWithArray:t.loads.allValues] allObjects],
                                                               @"prunes": @(t.prunes), @"pruned": @(t.pruned), @"prune_timeouts": @(t.pruneTimeouts),
                                                               @"held_at": @(t.heldAt), @"shown_at": @(t.shownAt), @"input_dropped_held": @(_inputDroppedHeld)}] options:0 error:nil];
    result[@"value"] = [[NSString alloc] initWithData:data encoding:NSUTF8StringEncoding];
  } else if ([cmd isEqualToString:@"eval"]) {
    NSString* js = AXStr(c, @"js");
    if (![self wake:t]) { [self complete:rid error:@"content_lost" result:nil]; return; }
    [t.web evaluateJavaScript:js ?: @"" completionHandler:^(id value, NSError* e) {
      NSString* text = nil;
      if (value && [NSJSONSerialization isValidJSONObject:@[value]]) {
        NSData* data = [NSJSONSerialization dataWithJSONObject:@[value] options:0 error:nil];
        text = [[NSString alloc] initWithData:data encoding:NSUTF8StringEncoding];
      }
      [self complete:rid error:e ? @"script_error" : nil result:@{@"value": text ?: @"[null]"}];
    }];
    return;
  } else if ([cmd isEqualToString:@"stall"]) {
    // Models WebKit's UI-process code blocking its main thread (a synchronous wait on a web
    // process, a deadlock). In the helper this stalls the helper; in the shell, the shell.
    double ms = AXDbl(c, @"ms", 0);
    if (ms > 0 && ms <= 20000) usleep((useconds_t)(ms * 1000));
  } else if ([cmd isEqualToString:@"kill_content"]) {
    // WebKit raises for a suspended page here too (review M2.3, finding 6): resumed first.
    if (![self wake:t]) error = @"content_lost";
    else if (Has(t.web, @"_killWebContentProcess")) ((void (*)(id, SEL))objc_msgSend)(t.web, NSSelectorFromString(@"_killWebContentProcess"));
    else error = @"unavailable";
#endif
  } else {
    error = @"unknown_command";
  }
  [self complete:rid error:error result:result];
}

- (NSString*)create:(NSDictionary*)c {
  uint64_t tid = AXU64(c, @"target");
  if (!tid) return @"bad_target";
  if (_targets[@(tid)]) return @"duplicate_target";
  if (_targets.count >= 64) return @"too_many_targets";
  double w = AXDbl(c, @"w", 0), h = AXDbl(c, @"h", 0);
  if (w < 1 || w > 16384 || h < 1 || h > 16384) return @"bad_size";
  WKWebViewConfiguration* config = [WKWebViewConfiguration new];
  config.websiteDataStore = _store;
  config.preferences.javaScriptCanOpenWindowsAutomatically = NO;
  config.preferences.elementFullscreenEnabled = NO;  // until the shell draws full screen itself
  if (self.reportsLifecycle && !self.freezeUnsupported) {  // only a host that may freeze needs to know what freezing would end
    [config.userContentController addUserScript:[[WKUserScript alloc] initWithSource:kTracker injectionTime:WKUserScriptInjectionTimeAtDocumentStart
                                                                     forMainFrameOnly:NO inContentWorld:WKContentWorld.pageWorld]];
    [config.userContentController addScriptMessageHandler:self contentWorld:WKContentWorld.pageWorld name:@"axioLife"];
  }
  // Observe trusted secondary clicks after site handlers, in a private content
  // world. Never read a field's value, a selection's contents or a password.
  NSString* menuScript =
    @"window.addEventListener('contextmenu',e=>{"
     "if(!e.isTrusted||e.defaultPrevented||e.button!==2)return;"
     "const el=e.composedPath().find(n=>n instanceof Element);if(!el)return;"
     "const a=el.closest('a[href]'),field=el.closest('input,textarea');"
     "const edit=!!el.isContentEditable||!!(field&&!field.disabled&&field.selectionStart!==null);"
     "const selected=field?field.type!=='password'&&field.selectionStart!==field.selectionEnd:!!(getSelection()&&!getSelection().isCollapsed);"
     "const link=a&&typeof a.href==='string'&&a.href.length<=8192&&/^https?:/.test(a.href)?a.href:'';"
     "window.webkit.messageHandlers.axioPageMenu.postMessage({editable:edit,selection:selected,link});e.preventDefault();"
     "},false);";
  WKContentWorld* menuWorld = [WKContentWorld worldWithName:@"AxioPageMenu"];
  [config.userContentController addUserScript:[[WKUserScript alloc] initWithSource:menuScript injectionTime:WKUserScriptInjectionTimeAtDocumentStart
                                                                  forMainFrameOnly:NO inContentWorld:menuWorld]];
  [config.userContentController addScriptMessageHandler:self contentWorld:menuWorld name:@"axioPageMenu"];
  WKWebView* web = [[WKWebView alloc] initWithFrame:NSMakeRect(0, 0, w, h) configuration:config];
  web.navigationDelegate = self;
  web.UIDelegate = self;
  // Every resource load in flight, from WebKit's own loader (private; checked at start). Set
  // only on a host that may freeze, like the tracker.
  if (self.reportsLifecycle && !self.freezeUnsupported)
    ((void (*)(id, SEL, id))objc_msgSend)(web, NSSelectorFromString(@"_setResourceLoadDelegate:"), self);
  web.allowsBackForwardNavigationGestures = NO;  // the shell owns swipes
  web.allowsMagnification = NO;
  AXTarget* t = [AXTarget new];
  t.ident = tid;
  t.web = web;
  t.visible = AXBoolField(c, @"visible", YES);
  t.pendingLatest = [NSMutableDictionary new];
  t.latestSentAt = [NSMutableDictionary new];
  t.pendingPermissionKinds = [NSMutableSet new];
  t.frameActivity = [NSMutableDictionary new];
  t.loads = [NSMutableDictionary new];
  t.noticeCounts = [NSMutableDictionary new];
  NSNumber* screenX = AXNum(c, @"screen_x"), *screenY = AXNum(c, @"screen_y");
  BOOL placed = screenX && screenY && fabs(screenX.doubleValue) <= 1e6 && fabs(screenY.doubleValue) <= 1e6;
  NSString* problem = [_placement placeView:web target:tid size:NSMakeSize(w, h) origin:placed ? NSMakePoint(screenX.doubleValue, screenY.doubleValue) : NSZeroPoint known:placed];
  if (problem) return problem;
  _targets[@(tid)] = t;
  // Nothing of a target is on screen before the shell acknowledged its first commit, and
  // the shell's cover is over a new target until it says otherwise.
  t.held = t.covered = YES;
  t.heldAt = AXNowMs();
  [self applyHold:t];
  // The first-paint signal of contract §17: private. Without it the engine waits for the
  // presentation after the commit and after the load (also private); `load` alone is no signal.
  if (Has(web, @"_setObservedRenderingProgressEvents:"))
    ((void (*)(id, SEL, NSUInteger))objc_msgSend)(web, NSSelectorFromString(@"_setObservedRenderingProgressEvents:"),
                                                 kFirstVisuallyNonEmptyLayout | kFirstPaint | kFirstMeaningfulPaint);
  NSNumber* scale = AXNum(c, @"scale");
  if (scale && scale.doubleValue >= 1 && scale.doubleValue <= 3 && Has(web, @"_setOverrideDeviceScaleFactor:"))
    ((void (*)(id, SEL, CGFloat))objc_msgSend)(web, NSSelectorFromString(@"_setOverrideDeviceScaleFactor:"), scale.doubleValue);
  for (NSString* key in @[@"title", @"URL", @"hasOnlySecureContent", @"canGoBack", @"canGoForward"]) [web addObserver:self forKeyPath:key options:0 context:(__bridge void*)t];
  t.observing = YES;
  [_placement setTarget:tid view:web visible:t.visible];
  NSString* state = AXStr(c, @"state");
  if (state.length) {
    // A discarded tab comes back from WebKit's own session state (public API): the
    // back/forward list and form state return, and the load is a history load.
    NSData* data = [[NSData alloc] initWithBase64EncodedString:state options:0];
    if (!data || data.length > 30000) return @"bad_state";
    t.shellNavId = AXU64(c, @"nav");
    t.stateRestorePending = YES;
    t.reportStateRestore = YES;
    // WebKit puts the scroll position back itself, but some time after the load. The shell
    // kept the position too: apply it at the load so "restored" means what it says.
    NSNumber* sx = AXNum(c, @"scroll_x"), *sy = AXNum(c, @"scroll_y");
    t.hasRestoreScroll = sx || sy;
    t.restoreX = MAX(0, sx.doubleValue);
    t.restoreY = MAX(0, sy.doubleValue);
    web.interactionState = data;
    return nil;
  }
  if (AXStr(c, @"url")) return [self navigate:t command:c];
  return nil;
}

- (NSString*)navigate:(AXTarget*)t command:(NSDictionary*)c {
  NSString* text = AXStr(c, @"url");
  if (!text.length) return @"bad_url";
  if (text.length > kMaxAddress) return @"url_too_long";
  NSURL* url = [NSURL URLWithString:text];
  if (!url || !AllowedURL(url)) return @"denied_url";
  if (![self wake:t]) return @"content_lost";  // a load of a frozen tab: the page runs again
  NSNumber* sx = AXNum(c, @"scroll_x"), *sy = AXNum(c, @"scroll_y");
  t.hasRestoreScroll = sx || sy;
  t.restoreX = MAX(0, sx.doubleValue);
  t.restoreY = MAX(0, sy.doubleValue);
  t.shellNavId = AXU64(c, @"nav");
  NSString* initiator = AXStr(c, @"initiator") ?: @"user";
  if ([initiator isEqualToString:@"page"]) {
    // A URL a page chose (restart of a tab whose last navigation the page started) must
    // not come back as a typed navigation: `loadRequest:` sends Sec-Fetch-Site: none and
    // SameSite=Strict cookies. Navigate from a blank document instead; WebKit then treats
    // it as a navigation started by content.
    NSData* json = [NSJSONSerialization dataWithJSONObject:@[url.absoluteString] options:0 error:nil];
    NSString* arg = [[NSString alloc] initWithData:json encoding:NSUTF8StringEncoding];
    t.shellNav = nil;
    t.pageRestorePending = YES;
    [t.web loadHTMLString:@"" baseURL:nil];
    WKWebView* web = t.web;
    dispatch_async(dispatch_get_main_queue(), ^{
      [web evaluateJavaScript:[NSString stringWithFormat:@"location.replace(%@[0])", arg] completionHandler:nil];
    });
    return nil;
  }
  t.pageRestorePending = t.stateRestorePending = NO;
  t.shellRequest = [NSURLRequest requestWithURL:url];
  t.shellReload = t.shellAllowed = t.shellStarted = NO;
  t.shellRetries = 0;
  t.shellNav = [t.web loadRequest:t.shellRequest];
  if (t.shellNav) [self watchShellNavigation:t];
  return t.shellNav ? nil : @"load_refused";
}

- (void)closeTarget:(AXTarget*)t {
  if (t.observing) for (NSString* key in @[@"title", @"URL", @"hasOnlySecureContent", @"canGoBack", @"canGoForward"]) [t.web removeObserver:self forKeyPath:key context:(__bridge void*)t];
  t.observing = NO;
  t.web.navigationDelegate = nil;
  t.web.UIDelegate = nil;
  [_placement removeTarget:t.ident view:t.web];
  [_targets removeObjectForKey:@(t.ident)];
}

- (void)closeAll {
  for (AXTarget* t in _targets.allValues) [self closeTarget:t];
}

- (NSDictionary*)processes {
  NSMutableDictionary* p = [NSMutableDictionary new];
  NSMutableArray* content = [NSMutableArray new];
  for (AXTarget* t in _targets.objectEnumerator) {
    int pid = PidOf(t.web, @"_webProcessIdentifier");
    if (pid > 0) [content addObject:@{@"target": @(t.ident), @"pid": @(pid)}];
    int gpu = PidOf(t.web, @"_gpuProcessIdentifier"), net = PidOf(t.web, @"_networkProcessIdentifier");
    if (gpu > 0) p[@"gpu"] = @(gpu);
    if (net > 0) p[@"network"] = @(net);
  }
  p[@"content"] = content;
  p[@"host"] = @(getpid());
  return p;
}

// ---- input ----

static NSEventModifierFlags Modifiers(NSDictionary* c) {
  uint64_t m = (uint64_t)AXDbl(c, @"mods", 0);  // 1 shift, 2 control, 4 option, 8 command
  return (m & 1 ? NSEventModifierFlagShift : 0) | (m & 2 ? NSEventModifierFlagControl : 0) |
         (m & 4 ? NSEventModifierFlagOption : 0) | (m & 8 ? NSEventModifierFlagCommand : 0);
}

// Target coordinates are logical px from the top left of the view.
- (NSPoint)windowPoint:(AXTarget*)t command:(NSDictionary*)c {
  NSSize size = t.web.bounds.size;
  double x = MIN(MAX(AXDbl(c, @"x", 0), 0), size.width), y = MIN(MAX(AXDbl(c, @"y", 0), 0), size.height);
  return [t.web convertPoint:(t.web.isFlipped ? NSMakePoint(x, y) : NSMakePoint(x, size.height - y)) toView:nil];
}

- (NSString*)mouse:(AXTarget*)t command:(NSDictionary*)c {
  NSString* type = AXStr(c, @"type");
  BOOL right = [AXStr(c, @"button") isEqualToString:@"right"];
  NSEventType kind;
  if ([type isEqualToString:@"move"]) kind = t.pressed ? NSEventTypeLeftMouseDragged : NSEventTypeMouseMoved;
  else if ([type isEqualToString:@"down"]) kind = right ? NSEventTypeRightMouseDown : NSEventTypeLeftMouseDown;
  else if ([type isEqualToString:@"up"]) kind = right ? NSEventTypeRightMouseUp : NSEventTypeLeftMouseUp;
  else return @"bad_type";
  if (kind == NSEventTypeLeftMouseDown) t.pressed = YES;
  if (kind == NSEventTypeLeftMouseUp) t.pressed = NO;
  if (kind == NSEventTypeRightMouseDown) t.rightPressed = YES;
  if (kind == NSEventTypeRightMouseUp) t.rightPressed = NO;
  NSInteger clicks = (NSInteger)MIN(MAX(AXDbl(c, @"clicks", 1), 0), 3);
  NSEvent* event = [NSEvent mouseEventWithType:kind location:[self windowPoint:t command:c] modifierFlags:Modifiers(c)
                                     timestamp:NSProcessInfo.processInfo.systemUptime windowNumber:t.web.window.windowNumber
                                       context:nil eventNumber:0 clickCount:clicks pressure:[type isEqualToString:@"down"] ? 1 : 0];
  if (!event) return @"no_event";
  switch (kind) {
    case NSEventTypeLeftMouseDown: [t.web mouseDown:event]; break;
    case NSEventTypeLeftMouseUp: [t.web mouseUp:event]; break;
    case NSEventTypeRightMouseDown: [t.web rightMouseDown:event]; break;
    case NSEventTypeRightMouseUp: [t.web rightMouseUp:event]; break;
    case NSEventTypeLeftMouseDragged: [t.web mouseDragged:event]; break;
    case NSEventTypeMouseMoved: {
      // AppKit sends hover to the owner of the view's active tracking area.
      // WKWebView uses a separate observer. Calling mouseMoved: on the view
      // itself loses plain movement even though mouseDragged: still works.
      for (NSTrackingArea* area in t.web.trackingAreas) {
        if (!(area.options & NSTrackingMouseMoved)) continue;
        id owner = area.owner;
        if (![owner respondsToSelector:@selector(mouseMoved:)]) continue;
        NSRect bounds = area.options & NSTrackingInVisibleRect ? t.web.visibleRect : area.rect;
        if (!NSPointInRect([t.web convertPoint:event.locationInWindow fromView:nil], bounds)) continue;
        [owner mouseMoved:event];
        return nil;
      }
      [t.web mouseMoved:event];
      break;
    }
    default: break;
  }
  return nil;
}

- (void)wheel:(AXTarget*)t command:(NSDictionary*)c {
  double dx = MIN(MAX(AXDbl(c, @"dx", 0), -10000), 10000), dy = MIN(MAX(AXDbl(c, @"dy", 0), -10000), 10000);
  CGEventRef cg = CGEventCreateScrollWheelEvent(NULL, kCGScrollEventUnitPixel, 2, (int32_t)dy, (int32_t)dx);
  if (!cg) return;
  NSPoint screen = [t.web.window convertPointToScreen:[self windowPoint:t command:c]];
  CGEventSetLocation(cg, CGPointMake(screen.x, NSScreen.screens.firstObject.frame.size.height - screen.y));
  NSEvent* event = [NSEvent eventWithCGEvent:cg];
  CFRelease(cg);
  if (event) [t.web scrollWheel:event];
}

- (NSString*)key:(AXTarget*)t command:(NSDictionary*)c {
  NSString* type = AXStr(c, @"type");
  BOOL down = [type isEqualToString:@"down"];
  if (!down && ![type isEqualToString:@"up"]) return @"bad_type";
  NSString* chars = AXStr(c, @"chars") ?: @"";
  if (chars.length > 4) return @"bad_chars";
  double code = AXDbl(c, @"keycode", -1);
  if (code < 0 || code > 0xFFFF) return @"bad_keycode";
  NSEvent* event = [NSEvent keyEventWithType:down ? NSEventTypeKeyDown : NSEventTypeKeyUp location:NSZeroPoint modifierFlags:Modifiers(c)
                                   timestamp:NSProcessInfo.processInfo.systemUptime windowNumber:t.web.window.windowNumber context:nil
                                  characters:chars charactersIgnoringModifiers:AXStr(c, @"unmodified") ?: chars
                                   isARepeat:AXBoolField(c, @"repeat", NO) keyCode:(unsigned short)code];
  if (!event) return @"no_event";
  if (!t.keysDown) t.keysDown = [NSMutableIndexSet indexSet];
  if (down) [t.keysDown addIndex:(NSUInteger)code]; else [t.keysDown removeIndex:(NSUInteger)code];
  if (down) [t.web keyDown:event]; else [t.web keyUp:event];
  [self reportTextInputSoon:t];
  return nil;
}

// The shell runs the platform input method (NSTextInputClient on its own view) and
// forwards the composition; WKWebView is itself an NSTextInputClient (public protocol).
- (NSString*)ime:(AXTarget*)t command:(NSDictionary*)c {
  NSString* op = AXStr(c, @"op"), *text = AXStr(c, @"text") ?: @"";
  if (text.length > 4096) return @"text_too_long";
  id<NSTextInputClient> client = (id<NSTextInputClient>)t.web;
  if ([op isEqualToString:@"set"]) {
    NSUInteger start = (NSUInteger)MIN(MAX(AXDbl(c, @"sel_start", text.length), 0), text.length);
    NSUInteger length = (NSUInteger)MIN(MAX(AXDbl(c, @"sel_len", 0), 0), text.length - start);
    [client setMarkedText:text selectedRange:NSMakeRange(start, length) replacementRange:NSMakeRange(NSNotFound, 0)];
    if (text.length) t.composing = YES;  // an empty set is IME_CANCEL's first step: the unmark ends it
  } else if ([op isEqualToString:@"commit"]) {
    [client insertText:text replacementRange:NSMakeRange(NSNotFound, 0)];
    t.composing = NO;
  } else if ([op isEqualToString:@"cancel"]) {
    [client unmarkText];
    t.composing = NO;
  } else {
    return @"bad_op";
  }
  [self reportTextInputSoon:t];
  return nil;
}

- (NSString*)deliverInput:(NSDictionary*)c target:(uint64_t)target gen:(uint64_t)gen {
  AXTarget* t = _targets[@(target)];
  if (!t) return @"unknown_target";
  if (!gen || gen != t.gen) return @"stale";
  // A frozen page runs nothing and WebKit refuses calls for it; a lost one never runs again.
  if (t.contentLost) return @"content_lost";
  if (t.pageSuspended) return @"suspended";
  NSString* cmd = AXStr(c, @"cmd");
  // Hidden or covered: only what ends input the page already got (the shell ends a key, a
  // button or a composition on the route it began on when the route changes, §17a.1 item 3).
  BOOL ending = [self endsInput:t command:c];
  if (!t.visible && !ending) return @"hidden";
  if (t.covered && !ending) return @"covered";
  if (!ending && [self dropInput:t]) return @"held";
  if ([cmd isEqualToString:@"mouse"]) return [self mouse:t command:c];
  if ([cmd isEqualToString:@"key"]) return [self key:t command:c];
  if ([cmd isEqualToString:@"ime"]) return [self ime:t command:c];
  if ([cmd isEqualToString:@"wheel"]) { [self wheel:t command:c]; return nil; }
  return @"bad_command";
}

// A release of a key or button the page got the press of, or the end of its composition.
- (BOOL)endsInput:(AXTarget*)t command:(NSDictionary*)c {
  NSString* cmd = AXStr(c, @"cmd"), *type = AXStr(c, @"type");
  if ([cmd isEqualToString:@"key"] && [type isEqualToString:@"up"]) {
    double code = AXDbl(c, @"keycode", -1);
    return code >= 0 && code <= 0xFFFF && [t.keysDown containsIndex:(NSUInteger)code];
  }
  if ([cmd isEqualToString:@"mouse"] && [type isEqualToString:@"up"])
    return [AXStr(c, @"button") isEqualToString:@"right"] ? t.rightPressed : t.pressed;
  // IME_FINISH (unmark) and IME_CANCEL (emptied, then unmarked) of an open composition.
  if ([cmd isEqualToString:@"ime"] && [AXStr(c, @"op") isEqualToString:@"cancel"]) return t.composing;
  if ([cmd isEqualToString:@"ime"] && [AXStr(c, @"op") isEqualToString:@"set"] && !AXStr(c, @"text").length) return t.composing;
  return NO;
}

- (BOOL)hasTarget:(uint64_t)target { return _targets[@(target)] != nil; }
- (NSSize)sizeOfTarget:(uint64_t)target { AXTarget* t = _targets[@(target)]; return t ? t.web.bounds.size : NSZeroSize; }
- (BOOL)targetVisible:(uint64_t)target { return _targets[@(target)].visible; }

- (void)afterPresentation:(uint64_t)target run:(dispatch_block_t)block {
  AXTarget* t = _targets[@(target)];
  __block BOOL ran = NO;
  dispatch_block_t once = ^{ if (!ran) { ran = YES; block(); } };
  if (t && !t.pageSuspended && !t.contentLost && Has(t.web, @"_doAfterNextPresentationUpdate:")) {
    ((void (*)(id, SEL, id))objc_msgSend)(t.web, NSSelectorFromString(@"_doAfterNextPresentationUpdate:"), once);
    [t.web setNeedsDisplay:YES];
  }
  // A view that is not in a window never presents: the answer still comes, later.
  dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 250 * NSEC_PER_MSEC), dispatch_get_main_queue(), once);
}

- (void)reportTextInputSoon:(AXTarget*)t {
  __weak AXTarget* weak = t;
  dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 30 * NSEC_PER_MSEC), dispatch_get_main_queue(), ^{ if (weak) [self reportTextInput:weak]; });
}

// The focused field's mode for contract §11. What matters is `password`: the shell then turns
// secure keyboard entry on and keeps the input method's candidate window away. WebKit's UI
// process knows it (its editor state says "in a password field" and it keeps a secure-input
// state from that); the only way to read it here is a private, testing-only property. Other
// modes (number, email, url, tel, search) are not told apart: `text`.
// NOT RUN: needs a focused password field, which makes WebKit turn secure keyboard entry on
// for the whole machine (tests/input.py password).
- (NSString*)fieldMode:(AXTarget*)t {
  // Fails closed: when WebKit cannot say, every editable field counts as a password field
  // (secure entry on, no input method). The helper refuses to start in that case; this is
  // what placement B is left with.
  if (!Has(t.web, @"_secureEventInputEnabledForTesting")) return @"password";
  return ((BOOL (*)(id, SEL))objc_msgSend)(t.web, NSSelectorFromString(@"_secureEventInputEnabledForTesting")) ? @"password" : @"text";
}

// Caret rectangle for the shell's input method window, in target coordinates. Asked
// asynchronously (WebKit's synchronous variant blocks on the content process).
- (void)reportTextInput:(AXTarget*)t {
  if (!t.focused || t.pageSuspended || t.contentLost || !Has(t.web, @"selectedRangeWithCompletionHandler:") || !Has(t.web, @"firstRectForCharacterRange:completionHandler:")) return;
  uint64_t gen = t.gen;
  __weak AXTarget* weak = t;
  [(id<AXAsyncTextInput>)t.web selectedRangeWithCompletionHandler:^(NSRange selected) {
    AXTarget* strong = weak;
    if (!strong || strong.gen != gen || !strong.focused || strong.pageSuspended || strong.contentLost) return;
    if (selected.location == NSNotFound) {
      [self emitLatest:@"text_input" target:strong fields:@{@"editable": @NO, @"mode": @"none"}];
      return;
    }
    [(id<AXAsyncTextInput>)strong.web firstRectForCharacterRange:NSMakeRange(selected.location, 0) completionHandler:^(NSRect screenRect, NSRange actual) {
      AXTarget* again = weak;
      if (!again || again.gen != gen || !again.focused || again.pageSuspended || again.contentLost || !again.web.window) return;
      NSRect inWindow = [again.web.window convertRectFromScreen:screenRect];
      NSRect inView = [again.web convertRect:inWindow fromView:nil];
      double y = again.web.isFlipped ? inView.origin.y : again.web.bounds.size.height - NSMaxY(inView);
      [self emitLatest:@"text_input" target:again fields:@{@"editable": @YES, @"mode": [self fieldMode:again], @"x": @(inView.origin.x), @"y": @(y), @"w": @(inView.size.width),
                                                          @"h": @(inView.size.height), @"composing": @([(id<NSTextInputClient>)again.web hasMarkedText])}];
    }];
  }];
}

// ---- state for discard and engine switch ----

- (void)captureState:(AXTarget*)t request:(uint64_t)rid {
  NSData* state = [t.web.interactionState isKindOfClass:NSData.class] ? t.web.interactionState : nil;
  if (state.length > 30000) state = nil;  // must fit one channel line; the shell then restores by URL
  NSString* url = CommittedURL(t.web).absoluteString ?: @"";
  if (![self wake:t]) {  // the scroll position cannot be read: the state and address still can
    [self complete:rid error:nil result:@{@"state": [state base64EncodedStringWithOptions:0] ?: @"", @"url": url, @"scroll_x": @0, @"scroll_y": @0}];
    return;
  }
  [t.web evaluateJavaScript:@"[scrollX, scrollY]" completionHandler:^(id value, NSError* e) {
    NSArray* xy = [value isKindOfClass:NSArray.class] && [value count] == 2 ? value : @[@0, @0];
    [self complete:rid error:nil result:@{@"state": [state base64EncodedStringWithOptions:0] ?: @"", @"url": url,
                                          @"scroll_x": xy[0], @"scroll_y": xy[1]}];
  }];
}

- (void)snapshot:(AXTarget*)t request:(uint64_t)rid path:(NSString*)path {
  if (!path.isAbsolutePath) { [self complete:rid error:@"bad_path" result:nil]; return; }
  if (![self wake:t]) { [self complete:rid error:@"content_lost" result:nil]; return; }
  [t.web takeSnapshotWithConfiguration:nil completionHandler:^(NSImage* image, NSError* e) {
    NSData* data = nil;
    if (image) {
      NSBitmapImageRep* rep = [[NSBitmapImageRep alloc] initWithCGImage:[image CGImageForProposedRect:NULL context:nil hints:nil]];
      data = [rep representationUsingType:NSBitmapImageFileTypeJPEG properties:@{NSImageCompressionFactor: @0.8}];
    }
    BOOL ok = data && [data writeToFile:path atomically:YES];
    [self complete:rid error:ok ? nil : @"snapshot_failed" result:@{@"bytes": @(data.length), @"w": @(image.size.width), @"h": @(image.size.height)}];
  }];
}

// ---- dev tools ----

- (NSString*)inspect:(AXTarget*)t command:(NSDictionary*)c result:(NSMutableDictionary*)result {
  NSString* op = AXStr(c, @"op");
  if ([op isEqualToString:@"allow"]) {
    // Public API (macOS 13.3): lets Safari's Web Inspector attach from the Develop menu.
    if (@available(macOS 13.3, *)) t.web.inspectable = AXBoolField(c, @"on", NO);
    if (@available(macOS 13.3, *)) result[@"inspectable"] = @(t.web.isInspectable);
    return nil;
  }
  if (!Has(t.web, @"_inspector")) return @"unavailable";
  id inspector = ((id (*)(id, SEL))objc_msgSend)(t.web, NSSelectorFromString(@"_inspector"));
  if ([op isEqualToString:@"show"] && [inspector respondsToSelector:NSSelectorFromString(@"show")]) ((void (*)(id, SEL))objc_msgSend)(inspector, NSSelectorFromString(@"show"));
  else if ([op isEqualToString:@"close"] && [inspector respondsToSelector:NSSelectorFromString(@"close")]) ((void (*)(id, SEL))objc_msgSend)(inspector, NSSelectorFromString(@"close"));
  else if (![op isEqualToString:@"status"]) return @"bad_op";
  BOOL (^flag)(NSString*) = ^BOOL(NSString* name) {
    return [inspector respondsToSelector:NSSelectorFromString(name)] && ((BOOL (*)(id, SEL))objc_msgSend)(inspector, NSSelectorFromString(name));
  };
  result[@"connected"] = @(flag(@"isConnected"));
  result[@"visible"] = @(flag(@"isVisible"));
  id view = [inspector respondsToSelector:NSSelectorFromString(@"inspectorWebView")] ? ((id (*)(id, SEL))objc_msgSend)(inspector, NSSelectorFromString(@"inspectorWebView")) : nil;
  result[@"inspector_view"] = view ? NSStringFromClass([view class]) : @"";
  NSWindow* window = [view isKindOfClass:NSView.class] ? [(NSView*)view window] : nil;
  result[@"inspector_window"] = window ? @(window.windowNumber) : @0;
  result[@"inspector_window_visible"] = @(window.isVisible);
  result[@"inspector_in_page_window"] = (window && window == t.web.window) ? @YES : @NO;
  return nil;
}

// ---- KVO: title, same-document URL, mixed content ----

static BOOL SameDocumentDelegateExists(void) {
  static BOOL exists;
  static dispatch_once_t once;
  dispatch_once(&once, ^{
    Protocol* p = objc_getProtocol("WKNavigationDelegatePrivate");
    exists = p && protocol_getMethodDescription(p, NSSelectorFromString(@"_webView:navigation:didSameDocumentNavigation:"), NO, YES).name != NULL;
    [(exists ? gUsed : gMissing) addObject:@"_webView:navigation:didSameDocumentNavigation:"];
  });
  return exists;
}

- (void)reportZoom:(AXTarget*)t {
  if (t.gen) [self emitLatest:@"zoom_state" target:t fields:@{@"percent": @(lround(t.web.pageZoom * 100))}];
}

- (void)reportHistory:(AXTarget*)t {
  if (t.gen) [self emitLatest:@"history_state" target:t fields:@{@"back": @(t.web.canGoBack), @"forward": @(t.web.canGoForward)}];
}

- (void)observeValueForKeyPath:(NSString*)keyPath ofObject:(id)object change:(NSDictionary*)change context:(void*)context {
  AXTarget* t = [self targetFor:object];
  if (!t) return;
  if ([keyPath isEqualToString:@"canGoBack"] || [keyPath isEqualToString:@"canGoForward"]) {
    [self reportHistory:t];
  } else if ([keyPath isEqualToString:@"title"]) {
    NSString* title = t.web.title ?: @"";
    if (title.length > 1024) title = [title substringToIndex:1024];
    [self emitLatest:@"title" target:t fields:@{@"title": title}];
  } else if ([keyPath isEqualToString:@"URL"]) {
    // Between commits this is a same-document change (fragment, pushState). The shell
    // accepts it only inside the committed origin.
    // WKWebView's URL also changes when a load to another page starts; only a change
    // inside the committed origin can be a same-document one.
    if (SameDocumentDelegateExists()) return;
    NSURL* now = CommittedURL(t.web);
    BOOL sameOrigin = t.committedURL && [now.scheme isEqual:t.committedURL.scheme] && [now.host isEqual:t.committedURL.host] &&
                      (now.port == t.committedURL.port || [now.port isEqual:t.committedURL.port]);
    if (sameOrigin && now.absoluteString.length && t.gen) [self emitLatest:@"url" target:t fields:@{@"url": now.absoluteString}];
  } else if ([keyPath isEqualToString:@"hasOnlySecureContent"]) {
    if (t.gen) [self emitLatest:@"security" target:t fields:@{@"secure_content": @(t.web.hasOnlySecureContent)}];
  }
}

// ---- WKNavigationDelegate ----

- (void)webView:(WKWebView*)web decidePolicyForNavigationAction:(WKNavigationAction*)action decisionHandler:(void (^)(WKNavigationActionPolicy))decide {
  AXTarget* t = [self targetFor:web];
  NSURL* url = action.request.URL;
  if (!action.targetFrame) {
    // window.open / target=_blank: the shell decides whether a tab opens. Nothing opens here.
    if (t && url.absoluteString.length <= 32768)
      [self emitNotice:@"new_window" target:t fields:@{@"url": url.absoluteString ?: @"", @"user_gesture": action.navigationType == WKNavigationTypeLinkActivated ? @YES : @NO}];
    decide(WKNavigationActionPolicyCancel);
    return;
  }
  BOOL mainFrame = action.targetFrame.isMainFrame;
  // The shell's own load (or a redirect of it): its WKNavigation is the one `loadRequest:`
  // or `reload` returned.
  WKNavigation* mainNav = mainFrame ? MainFrameNavigation(action) : nil;
  BOOL shells = t && t.shellNav && mainNav == t.shellNav;
  // A refused load of the shell's own ends its navigation here: WebKit reports no failure
  // for a navigation its policy cancelled, so the shell would wait for it forever.
  void (^endShells)(void) = ^{
    if (!shells) return;
    [self emit:@"nav_fail" target:t fields:@{@"nav": @(t.shellNavId), @"certificate": @NO, @"cancelled": @NO, @"url": @"", @"code": @0, @"provisional": @YES}];
    t.shellNav = nil;
    t.shellNavId = 0;
  };
  if (mainFrame && !AllowedURL(url) && ![url.scheme isEqualToString:@"about"]) {
    if (t) [self emitNotice:@"blocked" target:t fields:@{@"scheme": url.scheme.length <= 32 ? (url.scheme ?: @"") : @""}];
    endShells();
    decide(WKNavigationActionPolicyCancel);
    return;
  }
  if (mainFrame && url.absoluteString.length > kMaxAddress) {
    // Refused before it starts (this method also sees redirects): no request, no commit, the
    // page stays. The shell hears of it as a failure carrying the address, which its schema
    // turns into `url_too_long` for this tab (Chromium review, over-long addresses).
    if (t) [self emit:@"nav_fail" target:t fields:@{@"nav": @(shells ? t.shellNavId : 0), @"certificate": @NO, @"cancelled": @NO, @"url": url.absoluteString}];
    if (shells) { t.shellNav = nil; t.shellNavId = 0; }
    decide(WKNavigationActionPolicyCancel);
    return;
  }
  if (mainFrame && t.shellNav && !shells) {
    // The shell's navigation goes first (review M1, finding 4). Until it commits or fails,
    // the page that is still there may not start a main-frame load of its own: each one
    // would replace the shell's load, and a page that navigates itself in a loop would keep
    // the user's address from ever loading. The page's load is cancelled, not deferred;
    // subframes and same-document changes are not affected.
    if (!mainNav) fprintf(stderr, "axio-wk main_nav_unknown target=%llu gen=%llu\n", t.ident, t.gen);
    // Refusing it is not always enough. WebKit asks this question for the shell's load
    // from the content process of the page that is still there; a load the page starts
    // there after this process allowed the shell's, and before the answer arrived, replaces
    // the shell's load in that process, and WebKit reports nothing (measured: the page's
    // load 2 ms after the shell's was allowed, and the shell's never started). So a page
    // load refused in that window means the shell's is gone: ask again.
    BOOL reissue = t.shellAllowed && !t.shellStarted;
    fprintf(stderr, "axio-wk page_nav_refused target=%llu gen=%llu at=%.3f reissue=%d\n", t.ident, t.gen, AXNowMs(), reissue);
    decide(WKNavigationActionPolicyCancel);
    if (reissue) {
      // After this answer, not from inside it; unless the shell has navigated again meanwhile.
      WKNavigation* lost = t.shellNav;
      __weak AXTarget* weak = t;
      dispatch_async(dispatch_get_main_queue(), ^{
        AXTarget* strong = weak;
        if (strong && strong.shellNav == lost && !strong.shellStarted && ![self reissueShellNavigation:strong]) [self giveUpShellNavigation:strong];
      });
    }
    return;
  }
  if (shells) t.shellAllowed = YES;
  if (action.shouldPerformDownload) { decide(WKNavigationActionPolicyDownload); return; }
  decide(WKNavigationActionPolicyAllow);
}

- (void)webView:(WKWebView*)web decidePolicyForNavigationResponse:(WKNavigationResponse*)response decisionHandler:(void (^)(WKNavigationResponsePolicy))decide {
  NSHTTPURLResponse* http = [response.response isKindOfClass:NSHTTPURLResponse.class] ? (NSHTTPURLResponse*)response.response : nil;
  if (response.isForMainFrame && http) fprintf(stderr, "axio-wk response status=%ld at=%.3f\n", (long)http.statusCode, AXNowMs());
  NSString* disposition = [http valueForHTTPHeaderField:@"Content-Disposition"].lowercaseString;
  if (!response.canShowMIMEType || [disposition hasPrefix:@"attachment"]) { decide(WKNavigationResponsePolicyDownload); return; }
  decide(WKNavigationResponsePolicyAllow);
}

- (void)webView:(WKWebView*)web didStartProvisionalNavigation:(WKNavigation*)navigation {
  AXTarget* t = [self targetFor:web];
  if (!t) return;
  BOOL fromShell = navigation && navigation == t.shellNav;
  if (fromShell) t.shellStarted = YES;
  fprintf(stderr, "axio-wk begin target=%llu gen=%llu at=%.3f\n", t.ident, t.gen, AXNowMs());
  NSString* url = web.URL.absoluteString ?: @"";
  NSDictionary* fields = @{@"url": url.length <= 32768 ? url : @"", @"nav": @(fromShell ? t.shellNavId : 0)};
  // A page can start navigations in a loop; only the newest of its own matters.
  if (fromShell) [self emit:@"nav_start" target:t fields:fields]; else [self emitLatest:@"nav_start" target:t fields:fields];
}

- (void)webView:(WKWebView*)web didCommitNavigation:(WKNavigation*)navigation {
  AXTarget* t = [self targetFor:web];
  if (!t) return;
  // The URL and the secure flag are the UI process's own state (WKWebView properties),
  // never a value read back from the page.
  BOOL fromShell = navigation && navigation == t.shellNav;
  if (t.stateRestorePending) { fromShell = YES; t.stateRestorePending = NO; }
  if (t.pageRestorePending && ![CommittedURL(web).absoluteString isEqualToString:@"about:blank"]) { fromShell = YES; t.pageRestorePending = NO; }
  t.gen += 1;
  // The host-side hold: the tree leaves the screen here, in the same turn in which this
  // process learns of the commit and before the shell can know. Whatever the new document
  // paints stays off screen until the shell's commit_ack for this generation.
  t.held = YES;
  t.heldAt = AXNowMs();
  [self applyHold:t];
  fprintf(stderr, "axio-wk commit target=%llu gen=%llu at=%.3f\n", t.ident, t.gen, t.heldAt);
  t.paintReported = NO;
  t.deferredPaint = nil;
  [t.frameActivity removeAllObjects];  // every frame's document is gone with the main frame's
  t.activityOverflow = NO;
  t.promptsThisDocument = 0;
  [t.noticeCounts removeAllObjects];
  [t.pendingLatest removeAllObjects];
  // The committed document's address, not `web.URL` (see CommittedURL).
  NSURL* committed = CommittedURL(web);
  NSString* url = committed.absoluteString ?: @"";
  if (![url isEqualToString:web.URL.absoluteString ?: @""])
    fprintf(stderr, "axio-wk commit_url_differs target=%llu gen=%llu shell_nav=%d\n", t.ident, t.gen, t.shellNav != nil);
  BOOL long_ = url.length > 32768;
  if (long_) {  // the origin is never cut
    NSURLComponents* parts = [NSURLComponents componentsWithURL:committed resolvingAgainstBaseURL:NO];
    parts.path = @"/"; parts.query = nil; parts.fragment = nil; parts.user = nil; parts.password = nil;
    url = parts.string.length <= 32768 ? (parts.string ?: @"") : @"";
  }
  t.committedURL = committed;
  [self emit:@"commit" target:t fields:@{@"url": url, @"url_too_long": @(long_), @"secure_content": @(web.hasOnlySecureContent),
                                         @"nav": @(fromShell ? t.shellNavId : 0)}];
  if (fromShell) { t.shellNav = nil; t.shellNavId = 0; t.shellRequest = nil; }
  [self reportHistory:t];
  [self reportZoom:t];
  [self reportLife:t refused:nil];
  if (!Has(web, @"_setObservedRenderingProgressEvents:")) [self afterPresentation:t generation:t.gen signal:@"commit"];
}

// Private first-paint signal (contract §17). The layer tree the shell shows is the one
// WebKit presents after this layout, so wait for that presentation before telling the shell.
- (void)_webView:(WKWebView*)web renderingProgressDidChange:(NSUInteger)events {
  AXTarget* t = [self targetFor:web];
  if (!t) return;
  [gUsed addObject:@"_webView:renderingProgressDidChange:"];
  if (![self isCongested]) [self emit:@"progress" target:t fields:@{@"events": @(events & 0xFFFF)}];  // informational
  if (events & kFirstVisuallyNonEmptyLayout) [self afterPresentation:t generation:t.gen signal:@"layout"];
}

- (void)afterPresentation:(AXTarget*)t generation:(uint64_t)gen signal:(NSString*)signal {
  // A late layout milestone after pagehide can outlive suspension. WebKit
  // raises if we ask a suspended view for another presentation. Do not wake
  // the tab or synthesize a paint. Re-arm only on resume of this document.
  if (!gen || t.gen != gen || t.paintReported || t.contentLost) return;
  if (t.pageSuspended) { t.deferredPaint = signal; return; }
  __weak AXTarget* weak = t;
  void (^report)(void) = ^{
    AXTarget* strong = weak;
    if (!strong || strong.gen != gen || strong.paintReported || strong.contentLost) return;
    if (strong.pageSuspended) { strong.deferredPaint = signal; return; }
    strong.paintReported = YES;
    [self readSiteIcon:strong];
    [self emit:@"first_paint" target:strong fields:@{@"signal": signal}];
  };
  // No presentation callback, no first_paint: the shell then keeps its cover. There is no
  // public moment that is known to come after the new document's pixels (`load` comes before).
  if (Has(t.web, @"_doAfterNextPresentationUpdate:"))
    ((void (*)(id, SEL, id))objc_msgSend)(t.web, NSSelectorFromString(@"_doAfterNextPresentationUpdate:"), report);
}

// Private: fragment and history.pushState changes. They never change the origin.
- (void)_webView:(WKWebView*)web navigation:(WKNavigation*)navigation didSameDocumentNavigation:(NSInteger)type {
  AXTarget* t = [self targetFor:web];
  // The committed document's new address. `web.URL` would be the shell's pending address
  // while a navigation of the shell is starting (review M1, finding 2).
  NSURL* committed = CommittedURL(web);
  NSString* url = committed.absoluteString;
  if (t && t.gen && url.length) [self emitLatest:@"url" target:t fields:@{@"url": url}];
  // A navigation of the shell that only changes the fragment ends here: WebKit makes it a
  // same-document change, with no commit and no failure (re-check of fix round 1, new
  // problem 1). The address goes to the shell as the same-document change above; its
  // navigation ends as one the shell need not wait for (`cancelled`, no failure).
  BOOL shells = t && t.shellNav && (navigation == t.shellNav || (!t.shellStarted && t.shellRequest && [committed isEqual:t.shellRequest.URL]));
  if (shells) {
    [self emit:@"nav_fail" target:t fields:@{@"nav": @(t.shellNavId), @"code": @0, @"provisional": @NO, @"certificate": @NO, @"cancelled": @YES,
                                             @"url": url.length <= kMaxAddress ? url : @""}];
    t.shellNav = nil;
    t.shellNavId = 0;
    t.shellRequest = nil;
    t.shellReload = NO;
  }
}

// Two distinct declared icons at most, one shared time and byte budget.
// Same origin and isolated-world decoding only. Never retry page navigation.
- (void)readSiteIcon:(AXTarget*)target {
  if (!target.gen || target.pageSuspended || target.contentLost || ![@[@"https", @"http"] containsObject:target.web.URL.scheme]) return;
  if (target.iconGeneration == target.gen) return;
  target.iconGeneration = target.gen;
  uint64_t gen = target.gen;
  __weak AXTarget* weak = target;
  NSString* script =
    @"if(document.readyState==='loading')await new Promise(r=>document.addEventListener('DOMContentLoaded',r,{once:true}));"
     "const candidates=new Map();"
     "for(const link of Array.from(document.querySelectorAll('link[rel~=icon i][href]')).slice(0,16)){"
     "let u;try{u=new URL(link.href);}catch{continue;}"
     "if(u.origin!==location.origin || !/^https?:$/.test(u.protocol) || u.username || u.password)continue;"
     "if(link.media && !matchMedia(link.media).matches)continue;"
     "const sizes=Array.from(link.sizes,s=>parseInt(s,10)).filter(n=>n>0);"
     "const vector=link.type==='image/svg+xml'||u.pathname.toLowerCase().endsWith('.svg');"
     "const rank=vector?90:sizes.length?Math.max(...sizes.slice(0,16).map(n=>n>=68?100-0.01*(n-68):n)):24;"
     "u.hash='';candidates.set(u.href,Math.max(rank,candidates.get(u.href)||0));}"
     "if(!candidates.size)candidates.set(new URL('/favicon.ico',location.href).href,0);"
     "const signal=AbortSignal.timeout(5000);let bytes=0;"
     "for(const [url] of Array.from(candidates).sort((a,b)=>b[1]-a[1]).slice(0,2)){try{"
     "const response=await fetch(url,{mode:'same-origin',credentials:'omit',redirect:'error',referrerPolicy:'no-referrer',signal});"
     "if(!response.ok || !response.body){await response.body?.cancel();continue;}"
     "const type=(response.headers.get('content-type')||'').split(';')[0].trim().toLowerCase();"
     "const limit=type==='image/png'?524288:262144;"
     "const reader=response.body.getReader(), chunks=[];"
     "for(;;){const {done,value}=await reader.read();if(done)break;"
     "if((bytes+=value.length)>limit){await reader.cancel();return;}chunks.push(value);}"
     "const blob=new Blob(chunks,{type});"
     // Only PNGs with a bounded IHDR can use the larger byte budget.
     // Check the bytes actually delivered before asking WebKit to decode.
     "if(blob.size>262144){"
     "const hdr=new DataView(await blob.slice(0,24).arrayBuffer());"
     "if(type!=='image/png'||hdr.getUint32(0)!==0x89504e47||hdr.getUint32(4)!==0x0d0a1a0a||"
     "hdr.getUint32(8)!==13||hdr.getUint32(12)!==0x49484452)continue;"
     "const width=hdr.getUint32(16),height=hdr.getUint32(20);"
     "if(!width||!height||width>512||height>512)continue;}"
     "let image;try{image=await createImageBitmap(blob);}catch{"
     "if(!/^image\\/svg\\+xml/i.test(blob.type))continue;"
     "const src=URL.createObjectURL(blob);try{image=new Image();image.src=src;await image.decode();}finally{URL.revokeObjectURL(src);}}"
     "const w=image.width,h=image.height;if(!w||!h)continue;"
     "const side=Math.min(68,Math.max(w,h)),s=side/Math.max(w,h);"
     "const ctx=new OffscreenCanvas(side,side).getContext('2d');ctx.imageSmoothingQuality='high';"
     "ctx.drawImage(image,Math.floor((side-w*s)/2),Math.floor((side-h*s)/2),w*s,h*s);image.close?.();"
     "const p=ctx.getImageData(0,0,side,side).data;let visible=false;"
     "for(let i=0;i<p.length;i+=4){const r=p[i];p[i]=p[i+2];p[i+2]=r;if(p[i+3])visible=true;}"
     "if(visible)return Array.from(p,v=>v.toString(16).padStart(2,'0')).join('');"
     "}catch{if(signal.aborted)return;}}";
  [target.web callAsyncJavaScript:script arguments:@{} inFrame:nil inContentWorld:WKContentWorld.defaultClientWorld
    completionHandler:^(id value, NSError* error) {
      AXTarget* current = weak;
      if (!current || current.gen != gen || error || ![value isKindOfClass:NSString.class] || ![value length] || [value length] > 68 * 68 * 8) return;
      [self emitLatest:@"favicon" target:current fields:@{@"bgra": value}];
    }];
}

- (void)webView:(WKWebView*)web didFinishNavigation:(WKNavigation*)navigation {
  AXTarget* t = [self targetFor:web];
  if (!t) return;
  [self reportLife:t refused:nil];  // a load is over
  fprintf(stderr, "axio-wk finished target=%llu gen=%llu at=%.3f\n", t.ident, t.gen, AXNowMs());
  [self readSiteIcon:t];
  // Autofocus can settle after the initial focus event and before any key.
  [self reportTextInputSoon:t];
  uint64_t gen = t.gen;
  __weak AXTarget* weak = t;
  void (^finish)(void) = ^{
    AXTarget* strong = weak;
    if (!strong || strong.gen != gen) return;
    [self emit:@"load" target:strong fields:nil];
    // Fallback for the first-paint signal: the load is done, wait one presentation.
    if (!strong.paintReported) [self afterPresentation:strong generation:gen signal:@"finish"];
  };
  if (t.hasRestoreScroll || t.reportStateRestore) {
    BOOL apply = t.hasRestoreScroll, afterState = t.reportStateRestore;
    NSString* scroll = [NSString stringWithFormat:@"scrollTo(%f, %f); 1", t.restoreX, t.restoreY];
    t.hasRestoreScroll = t.reportStateRestore = NO;
    BOOL canWait = Has(web, @"_doAfterNextPresentationUpdate:");
    void (^presented)(void (^)(void)) = ^(void (^next)(void)) {
      AXTarget* strong = weak;
      if (!strong || strong.gen != gen) return;
      if (![self wake:strong]) return;
      if (canWait) ((void (*)(id, SEL, id))objc_msgSend)(strong.web, NSSelectorFromString(@"_doAfterNextPresentationUpdate:"), next);
      else next();
    };
    // "restored" carries where the page really is, read after the presentation that shows it.
    void (^report)(void) = ^{
      AXTarget* strong = weak;
      if (!strong || strong.gen != gen) return;
      if (![self wake:strong]) return;
      [strong.web evaluateJavaScript:@"[scrollX, scrollY]" completionHandler:^(id value, NSError* e) {
        AXTarget* again = weak;
        if (again && again.gen == gen) [self emit:@"restored" target:again fields:@{@"scroll_y": [value isKindOfClass:NSArray.class] && [value count] == 2 ? value[1] : @0}];
      }];
    };
    void (^place)(void) = ^{
      AXTarget* strong = weak;
      if (!strong || strong.gen != gen) return;
      if (!apply) { report(); return; }
      if (![self wake:strong]) return;
      [strong.web evaluateJavaScript:scroll completionHandler:^(id value, NSError* e) { presented(report); }];
    };
    // After a session-state load WebKit puts its own position back just after the load, and
    // that position can be older than the shell's (the state lags a scroll by up to seconds).
    // Let WebKit go first, then apply the shell's.
    if (afterState) presented(place); else place();
  }
  finish();
}

- (void)fail:(WKWebView*)web navigation:(WKNavigation*)navigation error:(NSError*)error provisional:(BOOL)provisional {
  AXTarget* t = [self targetFor:web];
  if (!t) return;
  BOOL fromShell = navigation && navigation == t.shellNav;
  NSInteger code = error.code;
  // Not failures: the shell or the page replaced the navigation, or it became a download
  // (WebKitErrorDomain 102, "frame load interrupted"). The page that was there stays.
  BOOL interrupted = code == NSURLErrorCancelled || ([error.domain isEqualToString:@"WebKitErrorDomain"] && code == 102);
  BOOL certificate = [error.domain isEqualToString:NSURLErrorDomain] && code <= NSURLErrorSecureConnectionFailed && code >= NSURLErrorClientCertificateRequired;
  NSString* url = [error.userInfo[NSURLErrorFailingURLStringErrorKey] isKindOfClass:NSString.class] ? error.userInfo[NSURLErrorFailingURLStringErrorKey] : @"";
  NSDictionary* fields = @{@"nav": @(fromShell ? t.shellNavId : 0), @"code": @(code), @"provisional": @(provisional),
                           @"certificate": @(certificate), @"cancelled": interrupted ? @YES : @NO,
                           @"url": url.length <= 32768 ? url : @""};
  fprintf(stderr, "axio-wk nav_fail target=%llu gen=%llu domain=%s code=%ld provisional=%d shell=%d\n", t.ident, t.gen, error.domain.UTF8String ?: "",
          (long)code, provisional, fromShell);
  if (fromShell && provisional && code == NSURLErrorCancelled && [error.domain isEqualToString:NSURLErrorDomain]) {
    // The shell's navigation goes first (review M1, finding 4): a load of the page's own that
    // was already under way when the shell asked, and so was not refused, cancels the
    // shell's when it commits. Nothing else cancels it here (the shell has no stop; a newer
    // navigation of the shell replaces `shellNav` first; a download is error 102), so ask
    // again, at most three times, under the same id. The page cannot start another one
    // meanwhile (decidePolicyForNavigationAction).
    if (![self reissueShellNavigation:t]) [self giveUpShellNavigation:t];
    return;
  }
  if (fromShell || certificate) [self emit:@"nav_fail" target:t fields:fields]; else [self emitLatest:@"nav_fail" target:t fields:fields];
  if (fromShell) { t.shellNav = nil; t.shellNavId = 0; t.shellRequest = nil; }
}

// The shell's navigation again, under the same id, after a load of the page replaced it
// (review M1, finding 4). At most three times per navigation; then the next failure or
// commit ends it as usual.
- (BOOL)reissueShellNavigation:(AXTarget*)t {
  // There is no previously committed page to displace a cold first load.
  // Never send a second request to recover that load, even on cancellation.
  if (!t.gen || t.shellRetries >= 3 || (!t.shellRequest && !t.shellReload)) return NO;
  t.shellRetries += 1;
  t.shellAllowed = t.shellStarted = NO;
  fprintf(stderr, "axio-wk shell_nav_reissued target=%llu gen=%llu at=%.3f n=%d\n", t.ident, t.gen, AXNowMs(), t.shellRetries);
  if (![self wake:t]) return NO;
  WKNavigation* again = t.shellRequest ? [t.web loadRequest:t.shellRequest] : [t.web reload];
  if (!again) return NO;
  t.shellNav = again;
  [self watchShellNavigation:t];
  return YES;
}

// The shell's navigation is over without a document of its own: the page won (the
// re-issues are used up, or its load vanished, below). The shell hears of it as a failed
// load of that address, so it is not pending any more and the committed document and its
// address stay; the page may navigate again (re-check of fix round 1, question 4c).
- (void)giveUpShellNavigation:(AXTarget*)t {
  if (!t.shellNav) return;
  fprintf(stderr, "axio-wk shell_nav_given_up target=%llu gen=%llu at=%.3f n=%d\n", t.ident, t.gen, AXNowMs(), t.shellRetries);
  NSString* url = t.shellRequest.URL.absoluteString ?: @"";
  [self emit:@"nav_fail" target:t fields:@{@"nav": @(t.shellNavId), @"code": @(NSURLErrorCancelled), @"provisional": @YES, @"certificate": @NO,
                                           @"cancelled": @NO, @"url": url.length <= kMaxAddress ? url : @""}];
  t.shellNav = nil;
  t.shellNavId = 0;
  t.shellRequest = nil;
  t.shellReload = NO;
}

// After a commit a shell load can be displaced by the old document.
// WebKit starts the shell's load in the old page's content process (its unload handlers,
// then the policy question): a `window.stop()` there ends it, and WebKit tells this process
// nothing (re-check, question 4c). It is issued again, within the cap, then given up. An
// initial load can instead be waiting for the content process to start.
// Give that one request the existing total budget, without restarting it.
static const NSTimeInterval kShellStartDeadline = 1.5;

- (void)watchShellNavigation:(AXTarget*)t {
  WKNavigation* watched = t.shellNav;
  __weak AXTarget* weak = t;
  BOOL initial = !t.gen;
  NSTimeInterval deadline = initial ? 4 * kShellStartDeadline : kShellStartDeadline;
  if (initial) fprintf(stderr, "axio-wk cold_request target=%llu gen=0 at=%.3f\n", t.ident, AXNowMs());
  dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(deadline * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
    AXTarget* strong = weak;
    if (!strong || !watched || strong.shellNav != watched || strong.shellStarted) return;
    fprintf(stderr, "axio-wk shell_nav_not_started target=%llu gen=%llu at=%.3f\n", strong.ident, strong.gen, AXNowMs());
    if (initial || ![self reissueShellNavigation:strong]) [self giveUpShellNavigation:strong];
  });
}

- (void)webView:(WKWebView*)web didFailProvisionalNavigation:(WKNavigation*)navigation withError:(NSError*)error {
  [self fail:web navigation:navigation error:error provisional:YES];
  AXTarget* t = [self targetFor:web];
  if (t) [self reportLife:t refused:nil];
}
- (void)webView:(WKWebView*)web didFailNavigation:(WKNavigation*)navigation withError:(NSError*)error {
  [self fail:web navigation:navigation error:error provisional:NO];
  AXTarget* t = [self targetFor:web];
  if (t) [self reportLife:t refused:nil];
}

- (void)webView:(WKWebView*)web didReceiveAuthenticationChallenge:(NSURLAuthenticationChallenge*)challenge
    completionHandler:(void (^)(NSURLSessionAuthChallengeDisposition, NSURLCredential*))done {
  // Server trust keeps the system's evaluation: a bad certificate fails the load and
  // nothing here can override it. Password prompts are the shell's (not built): cancel.
  if ([challenge.protectionSpace.authenticationMethod isEqualToString:NSURLAuthenticationMethodServerTrust]) done(NSURLSessionAuthChallengePerformDefaultHandling, nil);
  else done(NSURLSessionAuthChallengeCancelAuthenticationChallenge, nil);
}

- (void)webViewWebContentProcessDidTerminate:(WKWebView*)web {
  AXTarget* t = [self targetFor:web];
  if (!t) return;
  [t.frameActivity removeAllObjects];
  t.activityOverflow = NO;
  [t.loads removeAllObjects];  // its loads ended with it
  t.loadsOverflow = NO;
  if (t.pageSuspended) {
    // WebKit keeps a page suspended when its process ends (WebPageProxy::resume needs a running
    // process) and raises on every later load: this view is done. Its tab shows the crash panel;
    // commands that would load answer `content_lost` and the shell closes the tab or makes a new one.
    t.contentLost = YES;
    fprintf(stderr, "axio-wk content_lost_while_suspended target=%llu\n", t.ident);
  }
  [self emit:@"content_crash" target:t fields:nil];
  [self reportLife:t refused:nil];
}
- (void)_webViewWebProcessDidBecomeUnresponsive:(WKWebView*)web {
  AXTarget* t = [self targetFor:web];
  if (t) [self emit:@"content_hang" target:t fields:@{@"responsive": @NO}];
}
- (void)_webViewWebProcessDidBecomeResponsive:(WKWebView*)web {
  AXTarget* t = [self targetFor:web];
  if (t) [self emit:@"content_hang" target:t fields:@{@"responsive": @YES}];
}

// ---- downloads: the shell chooses whether and where ----

- (void)webView:(WKWebView*)web navigationResponse:(WKNavigationResponse*)response didBecomeDownload:(WKDownload*)download {
  download.delegate = self;
  AXTarget* t = [self targetFor:web];
  if (t) [_downloadTargets setObject:t forKey:download];
}
- (void)webView:(WKWebView*)web navigationAction:(WKNavigationAction*)action didBecomeDownload:(WKDownload*)download {
  download.delegate = self;
  AXTarget* t = [self targetFor:web];
  if (t) [_downloadTargets setObject:t forKey:download];
}
- (void)download:(WKDownload*)download decideDestinationUsingResponse:(NSURLResponse*)response suggestedFilename:(NSString*)name completionHandler:(void (^)(NSURL*))done {
  AXTarget* t = [_downloadTargets objectForKey:download];
  // One question at a time per target; none while the shell is behind on reading (it would
  // only queue). The refusal is the user's "no", and the shell is told nothing.
  if (!t || t.pendingDownloads >= 1 || ++t.promptsThisDocument > 8 || [self isCongested]) {
    if (t && [self isCongested]) _refusedCongested += 1;
    done(nil);
    return;
  }
  t.pendingDownloads += 1;
  uint64_t dl = ++_nextId;
  [_downloadIds setObject:@(dl) forKey:download];
  __weak AXTarget* weak = t;
  __weak AXWKEngine* me = self;
  _downloadDecisions[@(dl)] = ^(NSURL* destination) {
    weak.pendingDownloads -= 1;
    done(destination);
    if (weak) [me reportLife:weak refused:nil];
  };
  NSString* shown = name.lastPathComponent ?: @"download";
  if (shown.length > 255) shown = [shown substringToIndex:255];
  _downloadNames[@(dl)] = shown;
  NSString* url = response.URL.absoluteString ?: @"";
  [self emit:@"download_request" target:t fields:@{@"dl": @(dl), @"filename": shown, @"url": url.length <= 32768 ? url : @"",
                                                   @"bytes": @(MAX(response.expectedContentLength, -1))}];
  [self reportLife:t refused:nil];
}
- (void)downloadDidFinish:(WKDownload*)download {
  NSNumber* dl = [_downloadIds objectForKey:download];
  if (dl) _emit(@"download_done", @{@"dl": dl, @"ok": @YES});
  AXTarget* t = [_downloadTargets objectForKey:download];
  [_downloadIds removeObjectForKey:download];
  [_downloadTargets removeObjectForKey:download];
  if (t && _targets[@(t.ident)] == t) [self reportLife:t refused:nil];
}
- (void)download:(WKDownload*)download didFailWithError:(NSError*)error resumeData:(NSData*)resumeData {
  NSNumber* dl = [_downloadIds objectForKey:download];
  if (dl) _emit(@"download_done", @{@"dl": dl, @"ok": @NO});
  AXTarget* t = [_downloadTargets objectForKey:download];
  [_downloadIds removeObjectForKey:download];
  [_downloadTargets removeObjectForKey:download];
  if (t && _targets[@(t.ident)] == t) [self reportLife:t refused:nil];
}

// The file an allowed download is written to: the suggested name without anything that
// would leave the folder or hide the file, made unique with the request id.
- (NSURL*)downloadDestination:(NSString*)suggested request:(uint64_t)req {
  if (!self.downloadDir.isAbsolutePath) return nil;
  NSMutableString* name = [NSMutableString new];
  for (NSUInteger i = 0; i < suggested.length && name.length < 200; i++) {
    unichar ch = [suggested characterAtIndex:i];
    BOOL plain = ch >= 0x20 && ch != '/' && ch != ':' && ch != '\\' && ch != 0x7f && !(ch >= 0x202a && ch <= 0x202e) && !(ch >= 0x2066 && ch <= 0x2069);
    [name appendFormat:@"%C", (unichar)(plain ? ch : '_')];
  }
  while ([name hasPrefix:@"."]) [name replaceCharactersInRange:NSMakeRange(0, 1) withString:@"_"];
  if (!name.length) [name setString:@"download"];
  NSString* file = [NSString stringWithFormat:@"%llu-%@", req, name];
  return [NSURL fileURLWithPath:[self.downloadDir stringByAppendingPathComponent:file]];
}

// ---- WKUIDelegate: prompts belong to the shell ----

- (WKWebView*)webView:(WKWebView*)web createWebViewWithConfiguration:(WKWebViewConfiguration*)configuration forNavigationAction:(WKNavigationAction*)action windowFeatures:(WKWindowFeatures*)features {
  AXTarget* t = [self targetFor:web];
  NSString* url = action.request.URL.absoluteString ?: @"";
  if (t && url.length <= 32768) [self emitNotice:@"new_window" target:t fields:@{@"url": url, @"user_gesture": action.navigationType == WKNavigationTypeLinkActivated ? @YES : @NO}];
  return nil;
}

- (BOOL)noteDialog:(WKWebView*)web kind:(NSString*)kind message:(NSString*)message {
  AXTarget* t = [self targetFor:web];
  if (!t) return NO;
  // The shell draws dialogs (not built): each is dismissed here and reported as a notice.
  [self emitNotice:@"dialog" target:t fields:@{@"kind": kind, @"message": message.length > 1024 ? [message substringToIndex:1024] : (message ?: @"")}];
  return YES;
}
- (void)webView:(WKWebView*)web runJavaScriptAlertPanelWithMessage:(NSString*)message initiatedByFrame:(WKFrameInfo*)frame completionHandler:(void (^)(void))done { [self noteDialog:web kind:@"alert" message:message]; done(); }
- (void)webView:(WKWebView*)web runJavaScriptConfirmPanelWithMessage:(NSString*)message initiatedByFrame:(WKFrameInfo*)frame completionHandler:(void (^)(BOOL))done { [self noteDialog:web kind:@"confirm" message:message]; done(NO); }
- (void)webView:(WKWebView*)web runJavaScriptTextInputPanelWithPrompt:(NSString*)prompt defaultText:(NSString*)text initiatedByFrame:(WKFrameInfo*)frame completionHandler:(void (^)(NSString*))done { [self noteDialog:web kind:@"prompt" message:prompt]; done(nil); }
- (void)webView:(WKWebView*)web runOpenPanelWithParameters:(WKOpenPanelParameters*)parameters initiatedByFrame:(WKFrameInfo*)frame completionHandler:(void (^)(NSArray<NSURL*>*))done {
  AXTarget* t = [self targetFor:web];
  if (t) [self emitNotice:@"file_picker" target:t fields:@{@"multiple": @(parameters.allowsMultipleSelection)}];
  done(nil);  // the shell's picker is not built: nothing is chosen
}

static NSString* OriginText(WKSecurityOrigin* origin) {
  NSString* text = origin.port ? [NSString stringWithFormat:@"%@://%@:%ld", origin.protocol, origin.host, (long)origin.port]
                               : [NSString stringWithFormat:@"%@://%@", origin.protocol, origin.host];
  return text.length <= 512 ? text : @"";
}

// One open question per target and kind; a page that asks in a loop gets "deny" for
// the repeats without another event. The shell answers; no answer in 60 s is a denial.
- (void)askPermission:(WKWebView*)web kind:(NSString*)kind origin:(WKSecurityOrigin*)origin answer:(void (^)(BOOL))answer {
  AXTarget* t = [self targetFor:web];
  // Only what axio-control/1 can ask (camera and microphone apart, never both at once; no
  // motion): anything else is denied here, without a question.
  static NSSet<NSString*>* asked;
  if (!asked) asked = [NSSet setWithArray:@[@"camera", @"microphone", @"geolocation", @"notifications"]];
  if (![asked containsObject:kind]) { answer(NO); return; }
  if (!t || [t.pendingPermissionKinds containsObject:kind] || ++t.promptsThisDocument > 8 || [self isCongested]) {
    if (t && [self isCongested]) _refusedCongested += 1;
    answer(NO);
    return;
  }
  [t.pendingPermissionKinds addObject:kind];
  uint64_t req = ++_nextId;
  __weak AXTarget* weak = t;
  __weak AXWKEngine* me = self;
  __block BOOL answered = NO;
  void (^once)(BOOL) = ^(BOOL grant) {
    if (answered) return;
    answered = YES;
    [weak.pendingPermissionKinds removeObject:kind];
    answer(grant);
    if (weak) [me reportLife:weak refused:nil];
  };
  _permissions[@(req)] = once;
  dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 60 * NSEC_PER_SEC), dispatch_get_main_queue(), ^{
    if (self->_permissions[@(req)]) { [self->_permissions removeObjectForKey:@(req)]; once(NO); }
  });
  [self emit:@"permission_request" target:t fields:@{@"req": @(req), @"kind": kind, @"origin": OriginText(origin)}];
  [self reportLife:t refused:nil];
}

- (void)webView:(WKWebView*)web requestMediaCapturePermissionForOrigin:(WKSecurityOrigin*)origin initiatedByFrame:(WKFrameInfo*)frame type:(WKMediaCaptureType)type decisionHandler:(void (^)(WKPermissionDecision))decide API_AVAILABLE(macos(12.0)) {
  NSString* kind = type == WKMediaCaptureTypeCamera ? @"camera" : type == WKMediaCaptureTypeMicrophone ? @"microphone" : @"camera+microphone";
  [self askPermission:web kind:kind origin:origin answer:^(BOOL grant) { decide(grant ? WKPermissionDecisionGrant : WKPermissionDecisionDeny); }];
}
- (void)webView:(WKWebView*)web requestDeviceOrientationAndMotionPermissionForOrigin:(WKSecurityOrigin*)origin initiatedByFrame:(WKFrameInfo*)frame decisionHandler:(void (^)(WKPermissionDecision))decide API_AVAILABLE(macos(12.0)) {
  [self askPermission:web kind:@"motion" origin:origin answer:^(BOOL grant) { decide(grant ? WKPermissionDecisionGrant : WKPermissionDecisionDeny); }];
}
// Private (WKUIDelegatePrivate): macOS has no public geolocation or notification prompt
// for WKWebView. Without these two methods WebKit denies both.
- (void)_webView:(WKWebView*)web requestGeolocationPermissionForOrigin:(WKSecurityOrigin*)origin initiatedByFrame:(WKFrameInfo*)frame decisionHandler:(void (^)(WKPermissionDecision))decide API_AVAILABLE(macos(12.0)) {
  [gUsed addObject:@"_webView:requestGeolocationPermissionForOrigin:initiatedByFrame:decisionHandler:"];
  [self askPermission:web kind:@"geolocation" origin:origin answer:^(BOOL grant) { decide(grant ? WKPermissionDecisionGrant : WKPermissionDecisionDeny); }];
}
- (void)_webView:(WKWebView*)web requestNotificationPermissionForSecurityOrigin:(WKSecurityOrigin*)origin decisionHandler:(void (^)(BOOL))decide {
  [gUsed addObject:@"_webView:requestNotificationPermissionForSecurityOrigin:decisionHandler:"];
  [self askPermission:web kind:@"notifications" origin:origin answer:decide];
}
- (void)_webView:(WKWebView*)web editorStateDidChange:(NSDictionary*)state {
  [gUsed addObject:@"_webView:editorStateDidChange:"];
  AXTarget* t = [self targetFor:web];
  if (t) [self reportTextInput:t];
}

@end
