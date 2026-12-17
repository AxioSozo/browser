// axio_wk_host: the WebKit engine host of placement A. One process per identity.
//
// It owns the WKWebViews (WebKit's UI-process code runs here, not in the shell) and
// publishes each target's layer tree through a CAContext that the shell shows with a
// CALayerHost. Its only connection to the shell is the socket at fd 3:
// newline-delimited JSON, commands in, events out (README "Protocol").
//
// Exit status: 64 protocol error, 70 start-up error (with a `fatal` event), 0 after
// `shutdown` or when the shell closed the channel. It never exits because the shell reads
// slowly: it holds back what its pages produce and, at the limit, waits in its writer.
#import "wk_engine.h"
#import "surface_channel.h"
#import <QuartzCore/QuartzCore.h>
#import <dirent.h>
#import <dlfcn.h>
#import <fcntl.h>
#import <poll.h>
#import <sandbox.h>
#import <servers/bootstrap.h>
#import <netinet/in.h>
#import <sys/socket.h>
#import <sys/un.h>
#import <sys/wait.h>
#import <objc/message.h>
#import <sys/socket.h>

static const int kChannelFd = 3;
static const NSUInteger kMaxLine = 64 * 1024;
// The shell reads at its own pace (contract §7.4: 32 lines per open target per refresh)
// and never ends this process for what its pages make it say. So the bound is here:
//  - above kSoftOutbox bytes or kSoftLines lines not yet written, the engine sends nothing a
//    page can multiply (wk_engine.m `isCongested`): the newest state waits, requests are
//    refused at the source. The heartbeat and answers still go, and stay near the front.
//  - what is left (commits, first paints, answers) needs a document load or a shell command
//    each. If even that reaches kHardOutbox, this process waits in its writer: the page
//    slows its own engine, as the contract has it.
static const NSUInteger kSoftOutbox = 256 * 1024;
static const NSUInteger kSoftLines = 128;
static const NSUInteger kHardOutbox = 4 * 1024 * 1024;

@protocol AXCAContext
+ (id)contextWithCGSConnection:(uint32_t)connection options:(NSDictionary*)options;
- (uint32_t)contextId;
- (void)setLayer:(CALayer*)layer;
- (CALayer*)layer;
- (void)invalidate;
@end
@protocol AXRemoteElement
+ (NSData*)remoteTokenForLocalUIElement:(id)element;
+ (void)setRemoteUIApp:(BOOL)flag;
- (id)initWithRemoteToken:(NSData*)token;
@end

// ---- the channel, host side ----
//
// Per-tab queues (contract §20.16, §21.8). The engine's events do not go to the socket in
// the order they happen across tabs: each target has its own queue, and the writer takes one
// line per queue in turn (the host's own lines, such as the heartbeat and answers, first).
// So a page that floods its tab delays only that tab's lines. Per target:
//  - critical lines (commit, first_paint, load, nav_fail, crash, hang, requests, layer) keep
//    their order and are never dropped: each needs a document load or a shell command;
//  - latest-state lines (title, url, security, loading, text_input, nav_start, notice) keep
//    only the newest per kind: a newer one replaces the one waiting;
//  - console lines are a ring of 256; the oldest is dropped and counted.
// Only what fits in kPumpBytes moves from the queues to the socket's outbox at a time, so
// the round-robin decides the order of nearly everything the shell reads.

static const NSUInteger kPumpBytes = 16 * 1024;
static const NSUInteger kLogRing = 256;

@interface AXTargetQueue : NSObject
@property(nonatomic) NSMutableArray<NSData*>* critical;
@property(nonatomic) NSMutableDictionary<NSString*, NSData*>* latest;
@property(nonatomic) NSMutableArray<NSString*>* latestOrder;
@property(nonatomic) NSMutableArray<NSData*>* log;
@end
@implementation AXTargetQueue
- (instancetype)init {
  self = [super init];
  _critical = [NSMutableArray new];
  _latest = [NSMutableDictionary new];
  _latestOrder = [NSMutableArray new];
  _log = [NSMutableArray new];
  return self;
}
- (BOOL)empty { return !_critical.count && !_latestOrder.count && !_log.count; }
@end

static NSMutableData* gOutbox;
static NSUInteger gOutboxLines;
static NSMutableArray<NSData*>* gHostQueue;                        // lines of no target
static NSMutableDictionary<NSNumber*, AXTargetQueue*>* gQueues;    // per target
static uint64_t gLastServed;                                       // round-robin position
static NSUInteger gQueuedLines, gQueuedBytes;
static dispatch_source_t gWriteSource;
static BOOL gWriteArmed;
static uint64_t gCongestedSends, gWriterWaits, gLogDropped, gLatestReplaced;

static BOOL Congested(void) {
  return gOutbox.length + gQueuedBytes > kSoftOutbox || gOutboxLines + gQueuedLines > kSoftLines;
}

static void Wrote(ssize_t n) {
  const char* bytes = gOutbox.bytes;
  for (ssize_t i = 0; i < n; i++) if (bytes[i] == '\n' && gOutboxLines) gOutboxLines -= 1;
  [gOutbox replaceBytesInRange:NSMakeRange(0, (NSUInteger)n) withBytes:NULL length:0];
}

// Writes the outbox without blocking. YES when it is empty.
static BOOL Flush(void) {
  while (gOutbox.length) {
    ssize_t n = write(kChannelFd, gOutbox.bytes, gOutbox.length);
    if (n > 0) { Wrote(n); continue; }
    if (n < 0 && errno == EINTR) continue;
    if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
      if (!gWriteArmed) { gWriteArmed = YES; dispatch_resume(gWriteSource); }
      return NO;
    }
    _exit(0);  // the shell is gone
  }
  return YES;
}

// The next queued line, round-robin: the host's own lines first, then one line of each
// target in turn (critical, then latest, then log). nil when every queue is empty.
static NSData* NextLine(void) {
  NSData* line = nil;
  if (gHostQueue.count) {
    line = gHostQueue.firstObject;
    [gHostQueue removeObjectAtIndex:0];
  } else if (gQueues.count) {
    NSArray<NSNumber*>* targets = [gQueues.allKeys sortedArrayUsingSelector:@selector(compare:)];
    NSNumber* pick = targets.firstObject;
    for (NSNumber* t in targets) if (t.unsignedLongLongValue > gLastServed) { pick = t; break; }
    AXTargetQueue* q = gQueues[pick];
    if (q.critical.count) {
      line = q.critical.firstObject;
      [q.critical removeObjectAtIndex:0];
    } else if (q.latestOrder.count) {
      NSString* key = q.latestOrder.firstObject;
      [q.latestOrder removeObjectAtIndex:0];
      line = q.latest[key];
      [q.latest removeObjectForKey:key];
    } else if (q.log.count) {
      line = q.log.firstObject;
      [q.log removeObjectAtIndex:0];
    }
    gLastServed = pick.unsignedLongLongValue;
    if ([q empty]) [gQueues removeObjectForKey:pick];
  }
  if (line) { gQueuedLines -= 1; gQueuedBytes -= line.length; }
  return line;
}

// Moves queued lines to the outbox while it has room, writing as it goes.
static void Pump(void) {
  for (;;) {
    while (gOutbox.length < kPumpBytes) {
      NSData* line = NextLine();
      if (!line) break;
      [gOutbox appendData:line];
      gOutboxLines += 1;
    }
    if (!Flush()) return;
    if (!gHostQueue.count && !gQueues.count) break;
  }
  if (gWriteArmed) { gWriteArmed = NO; dispatch_suspend(gWriteSource); }
}

static void Drain(void) { Pump(); }

typedef NS_ENUM(int, AXLineClass) { AXLineCritical, AXLineLatest, AXLineLog };

static AXLineClass ClassOf(NSString* name) {
  static NSSet* latest;
  static dispatch_once_t once;
  dispatch_once(&once, ^{ latest = [NSSet setWithArray:@[@"page_menu", @"favicon", @"history_state", @"zoom_state", @"title", @"url", @"security", @"loading", @"text_input", @"nav_start", @"notice"]]; });
  if ([name isEqualToString:@"console"]) return AXLineLog;
  return [latest containsObject:name] ? AXLineLatest : AXLineCritical;
}

// One event line, exactly as given: the shell's schema (`axio-control/1`, native-engine
// `schema.rs`) refuses any field an event does not have, so nothing is added here.
static void Send(NSString* name, NSDictionary* fields) {
  NSMutableDictionary* all = [NSMutableDictionary dictionaryWithDictionary:fields ?: @{}];
  all[@"event"] = name;
  NSData* json = [NSJSONSerialization dataWithJSONObject:all options:0 error:nil];
  if (!json || json.length >= kMaxLine) return;  // never a line the shell must refuse
  if (Congested()) gCongestedSends += 1;
  NSMutableData* line = [json mutableCopy];
  [line appendBytes:"\n" length:1];
  uint64_t target = [fields[@"target"] isKindOfClass:NSNumber.class] ? [fields[@"target"] unsignedLongLongValue] : 0;
  gQueuedLines += 1;
  gQueuedBytes += line.length;
  if (!target) {
    [gHostQueue addObject:line];
  } else {
    AXTargetQueue* q = gQueues[@(target)];
    if (!q) { q = [AXTargetQueue new]; gQueues[@(target)] = q; }
    switch (ClassOf(name)) {
      case AXLineCritical: [q.critical addObject:line]; break;
      case AXLineLatest: {
        NSString* key = [name isEqualToString:@"notice"] ? [NSString stringWithFormat:@"notice:%@", fields[@"kind"]] : name;
        NSData* old = q.latest[key];
        if (old) { gQueuedLines -= 1; gQueuedBytes -= old.length; gLatestReplaced += 1; }
        else [q.latestOrder addObject:key];
        q.latest[key] = line;
        break;
      }
      case AXLineLog:
        if (q.log.count >= kLogRing) {
          gQueuedLines -= 1; gQueuedBytes -= q.log.firstObject.length; gLogDropped += 1;
          [q.log removeObjectAtIndex:0];
        }
        [q.log addObject:line];
        break;
    }
  }
  Pump();
  if (gOutbox.length + gQueuedBytes > kHardOutbox) {
    // Wait in the writer until the shell has read most of it. A shell that is gone closes
    // the socket and ends this process; a shell that never reads again kills it.
    gWriterWaits += 1;
    int flags = fcntl(kChannelFd, F_GETFL);
    fcntl(kChannelFd, F_SETFL, flags & ~O_NONBLOCK);
    while (gOutbox.length + gQueuedBytes > kSoftOutbox) {
      while (gOutbox.length < kPumpBytes) {
        NSData* next = NextLine();
        if (!next) break;
        [gOutbox appendData:next];
        gOutboxLines += 1;
      }
      ssize_t n = write(kChannelFd, gOutbox.bytes, MIN(gOutbox.length, (NSUInteger)65536));
      if (n > 0) Wrote(n);
      else if (!(n < 0 && errno == EINTR)) _exit(0);
    }
    fcntl(kChannelFd, F_SETFL, flags | O_NONBLOCK);
    Pump();
  }
}

static void Fatal(NSString* reason, int status) {
  Send(@"fatal", @{@"reason": reason});
  // Blocking for the last line is fine: the process ends here.
  fcntl(kChannelFd, F_SETFL, fcntl(kChannelFd, F_GETFL) & ~O_NONBLOCK);
  Drain();
  _exit(status);
}

// ---- the helper's sandbox (review finding 5) ----
//
// A seatbelt profile this process puts on itself at `init`, before any WebKit object exists
// and before any page is loaded. It is a deny list on top of "allow default", not a
// deny-default profile: it takes away what the review named (the other identities' stores,
// the other engines' profiles, the user's files, the pasteboard) and the ways to start
// something else. Mach services, IOKit, the network and system files stay open.
//   - the home folder and /Volumes: no read, no write, and no sandbox extension may be issued
//     for them (an extension is how WebKit's UI process opens a folder to its networking
//     process, and a process may consume its own);
//   - except this identity's store, ~/Library/WebKit/<bundle id>/WebsiteDataStore/<uuid>,
//     its cache folder, and the folders the shell grants in `init` (downloads staging);
//   - no pasteboard service (contract §14), no fork, no exec, no LaunchServices open, no
//     Apple events.
// Fails closed: the helper does not serve unsandboxed unless `init` says "sandbox": false
// (tests only), and it checks after applying that its home folder is closed.
static NSString* Quoted(NSString* path) {  // nil when the path cannot be written in a profile
  if (!path.isAbsolutePath || [path containsString:@"\""] || [path containsString:@"\\"] || [path containsString:@"\n"]) return nil;
  return [NSString stringWithFormat:@"\"%@\"", path];
}

#ifdef AXIO_TEST_HOOKS
static NSDictionary* TryConnect(int fd, const struct sockaddr* address, socklen_t length) {
  int failed = 0;
  char reply[64] = {0};
  ssize_t got = -1;
  if (fd < 0) return @{@"errno": @(errno), @"reply": @""};
  if (connect(fd, address, length) != 0) failed = errno;
  else { (void)write(fd, "hello\n", 6); got = read(fd, reply, sizeof reply - 1); }
  close(fd);
  return @{@"errno": @(failed), @"reply": got > 0 ? (@(reply) ?: @"") : @""};
}
#endif

static void QuietExit(int sig) { _exit(80 + (sig & 31)); }

// `strict` (review 2, an attempt, not the default): the same rules on top of "deny default".
// What is allowed is then a list of whole classes (reading outside the home folder, Mach
// look-ups, IOKit, reading preferences), not of single services: it closes what the deny
// list leaves open by default (writing preferences, sockets, the network, writing outside
// the store) and nothing finer. tests/sandbox.py says what each profile closes.
// `loopbackPort` (strict only): the one loopback TCP port the profile leaves open (a test
// fixture); 0 leaves none.
static NSString* ApplySandbox(NSString* identity, NSArray* grants, BOOL strict, int loopbackPort) {
  char real[PATH_MAX];
  if (!realpath(NSHomeDirectory().fileSystemRepresentation, real)) return @"sandbox_no_home";
  NSString* home = @(real);
  NSString* bundle = NSBundle.mainBundle.bundleIdentifier ?: @"dev.axiosozo.native.webkit-host";
  NSUUID* uuid = identity ? [[NSUUID alloc] initWithUUIDString:identity] : nil;
  if (identity && !uuid) return @"sandbox_bad_identity";
  NSMutableArray<NSString*>* open = [NSMutableArray new];    // read, write, extensions
  NSMutableArray<NSString*>* visible = [NSMutableArray new]; // metadata only: the folders above them
  NSArray<NSString*>* roots = @[[NSString stringWithFormat:@"%@/Library/WebKit/%@/WebsiteDataStore", home, bundle],
                                [NSString stringWithFormat:@"%@/Library/Caches/%@/WebKit/WebsiteDataStore", home, bundle]];
  for (NSString* root in roots) {
    for (NSString* p = root; p.length >= home.length; p = p.stringByDeletingLastPathComponent) [visible addObject:p];
    if (!uuid) continue;
    // Made here, by name, so that the profile need not allow creating anything beside it.
    NSString* mine = [root stringByAppendingPathComponent:uuid.UUIDString];
    [NSFileManager.defaultManager createDirectoryAtPath:mine withIntermediateDirectories:YES attributes:nil error:nil];
    [open addObject:mine];
    [open addObject:[root stringByAppendingPathComponent:uuid.UUIDString.lowercaseString]];
  }
  for (id grant in grants) {
    if (![grant isKindOfClass:NSString.class] || !realpath([grant fileSystemRepresentation], real)) return @"sandbox_bad_grant";
    [open addObject:@(real)];
    // WebKit resolves a download's destination with realpath before it opens the folder to
    // its networking process: the folders above a granted one must be visible by name
    // (metadata only; they cannot be listed or read).
    for (NSString* p = [@(real) stringByDeletingLastPathComponent]; p.length > 1 && ![visible containsObject:p]; p = p.stringByDeletingLastPathComponent) [visible addObject:p];
  }
  NSMutableString* profile = [NSMutableString stringWithString:@"(version 1)\n(allow default)\n"];
  NSString* quotedHome = Quoted(home);
  if (!quotedHome) return @"sandbox_bad_home";
  if (strict) {
    char temp[PATH_MAX] = {0}, cache[PATH_MAX] = {0};
    if (!confstr(_CS_DARWIN_USER_TEMP_DIR, temp, sizeof temp) || !confstr(_CS_DARWIN_USER_CACHE_DIR, cache, sizeof cache)) return @"sandbox_no_temp";
    if (!realpath(temp, real)) return @"sandbox_no_temp";
    NSString* tempDir = @(real);
    if (!realpath(cache, real)) return @"sandbox_no_temp";
    NSString* cacheDir = @(real);
    if (!Quoted(tempDir) || !Quoted(cacheDir)) return @"sandbox_bad_path";
    profile = [NSMutableString stringWithString:@"(version 1)\n(deny default)\n(import \"system.sb\")\n"
               // Attempt 1 (16:05) allowed mach-lookup, mach-register, iokit-open, iokit-get-properties,
               // ipc-posix-shm*, ipc-posix-sem* by name: the helper said hello, no page committed.
               // Attempt 2: whole classes. Not allowed: network*, user-preference-write, writing
               // outside the folders below, fork, exec, lsopen, Apple events, launchd jobs, devices.
               "(allow file-read*)\n(allow file-map-executable)\n(allow file-ioctl)\n"
               "(allow file-issue-extension)\n(allow mach-issue-extension)\n(allow iokit-issue-extension)\n(allow generic-issue-extension)\n"
               "(allow process-info*)\n(allow process-codesigning*)\n(allow sysctl-read)\n(allow system-info)\n(allow system-fsctl)\n(allow system-sched)\n"
               "(allow signal (target self))\n(allow signal (target children))\n"
               "(allow mach*)\n(allow iokit*)\n(allow ipc*)\n(allow syscall*)\n(allow system-mac-syscall)\n"
               "(allow necp-client-open)\n(allow system-necp-client-action)\n"
               "(allow user-preference-read)\n(allow distributed-notification-post)\n(allow darwin-notification-post)\n"];
    [profile appendFormat:@"(allow file-write* (subpath %@) (subpath %@))\n", Quoted(tempDir), Quoted(cacheDir)];
    // Attempt 3 (M1 item 6), the last. Lead from attempt 2 (findings 5a): with no network rule
    // the first navigation failed at once with NSURLErrorUnknown and no denial was logged.
    // WebKit's networking process attributes each load to the UI process (this one), and the
    // system then judges the flow by this process's network rule. So outbound IP is allowed,
    // loopback is not (every local service, without a page's origin rules), and unix sockets
    // stay closed (they are `remote unix-socket`, not `remote ip`: the ssh agent's socket).
    // Attempt 4 (12 Dec 2026, after the first on-screen run): the one unix socket a load needs
    // is the system resolver's. With it closed, every navigation failed at once with
    // NSURLErrorUnknown (-1) and no logged denial; with it open (and nothing else added) pages
    // load. Found by bisecting the classes the profile leaves closed on the MacBook. Every
    // other unix socket stays closed. Known gap (webkit.rs sandbox_strict_loads_pages records
    // it): the `localhost` rules below do not stop a page reaching another loopback port,
    // because WebKit's networking process makes that connection under its own sandbox.
    [profile appendString:@"(allow system-socket)\n(allow network-outbound (remote ip \"*:*\"))\n"
                          "(deny network-outbound (remote ip \"localhost:*\"))\n"
                          "(allow network-outbound (remote unix-socket (path-literal \"/private/var/run/mDNSResponder\")))\n"];
    if (loopbackPort > 0 && loopbackPort < 65536)
      [profile appendFormat:@"(allow network-outbound (remote ip \"localhost:%d\"))\n", loopbackPort];
  }
  [profile appendFormat:@"(deny file-read* file-write* file-issue-extension (subpath %@) (subpath \"/Volumes\"))\n", quotedHome];
  for (NSString* p in visible) {
    if (!Quoted(p)) return @"sandbox_bad_path";
    [profile appendFormat:@"(allow file-read-metadata (literal %@))\n", Quoted(p)];
  }
  for (NSString* p in open) {
    if (!Quoted(p)) return @"sandbox_bad_path";
    [profile appendFormat:@"(allow file-read* file-write* file-issue-extension (subpath %@))\n", Quoted(p)];
  }
  [profile appendString:@"(deny mach-lookup (global-name \"com.apple.pasteboard.1\"))\n"
                         "(deny process-fork)\n(deny process-exec*)\n(deny lsopen)\n(deny appleevent-send)\n"];
  char* error = NULL;
  if (sandbox_init(profile.UTF8String, 0, &error) != 0) {
    NSString* why = [NSString stringWithFormat:@"sandbox_init: %s", error ?: "failed"];
    if (error) sandbox_free_error(error);
    return why.length > 200 ? [why substringToIndex:200] : why;
  }
  // It must hold, not just have been accepted.
  DIR* listing = opendir(home.fileSystemRepresentation);
  if (listing) { closedir(listing); return @"sandbox_not_effective"; }
  return nil;
}

// The shell's first line, `init`, read before AppKit starts so that the sandbox is on before
// this process connects to anything (the pasteboard server among them). Blocking, at most
// 10 s; the line stays in `inbox` for the normal reader.
static NSDictionary* PeekInit(NSMutableData* inbox) {
  double deadline = AXNowMs() + 10000;
  for (;;) {
    const char* bytes = inbox.bytes;
    const char* newline = inbox.length ? memchr(bytes, '\n', inbox.length) : NULL;
    if (newline) {
      id first = [NSJSONSerialization JSONObjectWithData:[inbox subdataWithRange:NSMakeRange(0, (NSUInteger)(newline - bytes))] options:0 error:nil];
      return [first isKindOfClass:NSDictionary.class] ? first : nil;
    }
    if (inbox.length > kMaxLine) return nil;
    int left = (int)(deadline - AXNowMs());
    if (left <= 0) return nil;
    struct pollfd wait = {kChannelFd, POLLIN, 0};
    int ready = poll(&wait, 1, left);
    if (ready < 0 && errno == EINTR) continue;
    if (ready <= 0) return nil;
    char buffer[4096];
    ssize_t n = read(kChannelFd, buffer, sizeof buffer);
    if (n < 0 && (errno == EINTR || errno == EAGAIN || errno == EWOULDBLOCK)) continue;
    if (n <= 0) return nil;
    [inbox appendBytes:buffer length:(NSUInteger)n];
  }
}

// ---- private API, fail closed ----

typedef uint32_t (*AXMainConnection)(void);
static Class gContextClass;
static AXMainConnection gMainConnection;
static Class gRemoteElementClass;
static NSString* gFreezeUnsupported;  // set by PrivateSelfTest: why this host never freezes, or nil

// `hidden` (test builds only, from `init`): one name treated as missing, so that the refusal
// itself is tested.
static NSString* PrivateSelfTest(NSString* hidden) {
  BOOL (^has)(NSString*) = ^BOOL(NSString* selector) {
    return ![hidden isEqualToString:selector] && [WKWebView instancesRespondToSelector:NSSelectorFromString(selector)];
  };
  // The lifecycle rule (contract §21.9): the shell's `freeze` is WebKit's page suspension, and
  // a tab that plays sound or captures the screen is never frozen. Without any of these names
  // the helper still serves pages but never freezes one ("background only", `freezable: false`),
  // and says so at start; it never freezes on a guess (review M2.3, finding 6).
  gFreezeUnsupported = nil;
  // A load in flight keeps a tab running (suspension ends it); WebKit's resource-load delegate is
  // the one count of them a page cannot fake (review M2.3 re-check, finding 5).
  for (NSString* name in @[@"_suspendPage:", @"_resumePage:", @"_isPlayingAudio", @"_displayCaptureState", @"_setResourceLoadDelegate:"])
    if (!has(name)) { gFreezeUnsupported = [name stringByAppendingString:@" is missing"]; break; }
  Class loadInfo = [hidden isEqualToString:@"_WKResourceLoadInfo"] ? Nil : NSClassFromString(@"_WKResourceLoadInfo");
  if (!gFreezeUnsupported && ![loadInfo instancesRespondToSelector:NSSelectorFromString(@"resourceLoadID")])
    gFreezeUnsupported = @"_WKResourceLoadInfo.resourceLoadID is missing";
  gContextClass = [hidden isEqualToString:@"CAContext"] ? Nil : NSClassFromString(@"CAContext");
  gMainConnection = (AXMainConnection)dlsym(RTLD_DEFAULT, "CGSMainConnectionID");
  if (!gMainConnection) return @"CGSMainConnectionID is missing";
  if (![gContextClass respondsToSelector:@selector(contextWithCGSConnection:options:)] ||
      ![gContextClass instancesRespondToSelector:@selector(contextId)] || ![gContextClass instancesRespondToSelector:@selector(setLayer:)] ||
      ![gContextClass instancesRespondToSelector:@selector(layer)])
    return @"CAContext is missing or lacks a method";
  id<AXCAContext> probe = [(Class<AXCAContext>)gContextClass contextWithCGSConnection:gMainConnection() options:@{}];
  CALayer* layer = [CALayer layer];
  [probe setLayer:layer];
  if (![probe contextId] || [probe layer] != layer) return @"CAContext gives no id or does not keep its layer";
  if (!has(@"_setWindowOcclusionDetectionEnabled:"))
    return @"WKWebView has no occlusion switch: a concealed view would not render";
  // The shell lifts its cover only when told that a presentation of the new document
  // happened. Without this call nothing can tell it, and every tab would stay covered.
  if (!has(@"_doAfterNextPresentationUpdate:"))
    return @"WKWebView has no presentation callback: no first paint could be reported";
  // The field mode (contract §11) comes from this property. Without it a password field
  // would be reported as text and the shell would never turn secure keyboard entry on.
  if (!has(@"_secureEventInputEnabledForTesting"))
    return @"WKWebView does not tell a password field: secure keyboard entry could not follow";
  // A commit is reported under the committed document's address. `URL` is the address of
  // a load the shell has asked for as soon as it asks, so without this property a page's
  // own commit could be reported under the shell's address (review M1, finding 1).
  if (!has(@"_committedURL"))
    return @"WKWebView does not tell the committed address: a commit could be reported under another";
  // The shell's navigation goes first: telling it from the page's own needs the
  // navigation an action belongs to (review M1, finding 4).
  if ([hidden isEqualToString:@"_mainFrameNavigation"] || ![WKNavigationAction instancesRespondToSelector:NSSelectorFromString(@"_mainFrameNavigation")])
    return @"WKNavigationAction does not tell its navigation: the shell's navigation could not go first";
  // Without the bridge WebKit tabs would have no accessibility at all: not served.
  Class remote = [hidden isEqualToString:@"NSAccessibilityRemoteUIElement"] ? Nil : NSClassFromString(@"NSAccessibilityRemoteUIElement");
  gRemoteElementClass = [remote respondsToSelector:@selector(remoteTokenForLocalUIElement:)] && [remote instancesRespondToSelector:@selector(initWithRemoteToken:)] ? remote : Nil;
  if (!gRemoteElementClass) return @"NSAccessibilityRemoteUIElement is missing: WebKit tabs would have no accessibility";
  return nil;
}

// ---- placement A: one concealed window and one published layer per target ----

// The shell's window is the key window as far as the user can tell; this window never
// is. WebKit asks the view's window whether it is key to decide focus, caret and
// selection colour, so the window answers with what the shell told us.
@interface AXConcealedWindow : NSWindow
@property BOOL shellFocused;
@end
@implementation AXConcealedWindow
- (BOOL)isKeyWindow { return self.shellFocused; }
- (BOOL)isMainWindow { return self.shellFocused; }
- (BOOL)canBecomeKeyWindow { return YES; }
- (BOOL)canBecomeMainWindow { return YES; }
@end

// The view that carries the web view. For assistive technology its parent is the
// element in the shell's window that shows this target, not this concealed window.
@interface AXSlotView : NSView
@property id shellParent;  // NSAccessibilityRemoteUIElement of the shell's container, or nil
@end
@implementation AXSlotView
- (id)accessibilityParent { return self.shellParent ?: [super accessibilityParent]; }
- (id)accessibilityWindow { return self.shellParent ? [self.shellParent accessibilityWindow] : [super accessibilityWindow]; }
- (id)accessibilityTopLevelUIElement { return self.shellParent ? [self.shellParent accessibilityTopLevelUIElement] : [super accessibilityTopLevelUIElement]; }
@end

@interface AXSlot : NSObject
@property AXConcealedWindow* window;
@property AXSlotView* content;
@property CALayer* root;       // the content view's backing layer
@property CALayer* container;  // what the context publishes
@property CALayer* stage;      // between the two: hidden while the target is held (commit until commit_ack)
@property BOOL published;
@property BOOL windowsAllowed;
@property id context;          // CAContext
@property BOOL lost;
@end
@implementation AXSlot
@end

// ---- the helper's windows are bound to the shell's cover (review 2) ----
//
// The published tree is clipped by the shell, but this process has a window-server connection
// and WebKit opens windows of its own next to its view: select lists, context menus, date and
// colour pickers, validation bubbles, tooltips. They are above the shell's window, so above
// its cover. Rule: a window that is not a target's concealed window may be on screen only
// while its target is visible, not covered by the shell and not held. Two layers:
//   1. the gate: NSWindow's public ordering methods are replaced; a window that may not open
//      is not ordered in.
//   2. the sweep: whenever the main run loop goes idle, and whenever a target stops being
//      allowed, every visible window is checked again and ordered out if it may not be there
//      (for what does not go through 1).
// A window belongs to the target whose concealed window is its ancestor, else to the active
// target: the one the shell last sent input to (focus does not count), for a second after
// that input, and none from the moment any target of this helper is hidden, covered or held.
// That is a guess at where the user is, not a rule: a list of a page that was busy when the
// user switched tabs is refused unless the user already gave the new tab input. The fix is
// menus drawn by the shell (re-check 2, problem 1).
static uint64_t gActiveTarget;
static double gActiveAt;
static const double kActiveForMs = 1000;
static uint64_t ActiveTarget(void) { return gActiveTarget && AXNowMs() - gActiveAt <= kActiveForMs ? gActiveTarget : 0; }
static uint64_t gWindowsOpened, gWindowsRefused, gWindowsClosed;
static double gWindowClosedAt;
static NSMapTable<NSWindow*, NSNumber*>* gExtraWindows;  // weak window -> its target
static void AXCloseWindowsOf(uint64_t target);

@interface AXHostPlacement : NSObject <AXPlacement>
@property NSMutableDictionary<NSNumber*, AXSlot*>* slots;
@property BOOL offscreen;        // the shell runs headless: keep even the transparent windows off every display
@property BOOL describeClasses;  // test: `layer_state` with `classes` lists the layer classes too
@property NSString* layerMode;   // "reparent": the content layer under a context of our own. "window": the window's own context
@end
@implementation AXHostPlacement
- (instancetype)init { self = [super init]; _slots = [NSMutableDictionary new]; return self; }

// Headless (the shell said `offscreen`): a concealed window is only ever put where no display is.
- (BOOL)allowed:(NSPoint)origin { return !self.offscreen || (origin.x <= -20000 && origin.y <= -20000); }

- (NSString*)placeView:(WKWebView*)view target:(uint64_t)target size:(NSSize)size origin:(NSPoint)origin known:(BOOL)known {
  AXSlot* slot = [AXSlot new];
  NSRect frame = NSMakeRect(0, 0, size.width, size.height);
  // The concealed window lies exactly under the target's content rectangle in the shell
  // window. WebKit positions its own UI from this window (select lists, context menus, date
  // and colour pickers, validation bubbles, tooltips): they then open over the page, where
  // the user expects them, and not at a screen corner (review finding 6).
  NSRect onDisplay = known && [self allowed:origin] ? NSMakeRect(origin.x, origin.y, size.width, size.height)
                                                    : (self.offscreen ? NSMakeRect(-30000, -30000, size.width, size.height) : frame);
  slot.window = [[AXConcealedWindow alloc] initWithContentRect:onDisplay styleMask:NSWindowStyleMaskBorderless backing:NSBackingStoreBuffered defer:NO];
  // Nobody may see or hit the window WebKit believes it draws into.
  slot.window.releasedWhenClosed = NO;
  slot.window.alphaValue = 0;
  slot.window.ignoresMouseEvents = YES;
  slot.window.hasShadow = NO;
  slot.window.excludedFromWindowsMenu = YES;
  slot.window.sharingType = NSWindowSharingNone;
  slot.window.animationBehavior = NSWindowAnimationBehaviorNone;
  slot.window.collectionBehavior = NSWindowCollectionBehaviorCanJoinAllSpaces | NSWindowCollectionBehaviorStationary |
                                   NSWindowCollectionBehaviorIgnoresCycle | NSWindowCollectionBehaviorFullScreenAuxiliary;
  slot.content = [[AXSlotView alloc] initWithFrame:frame];
  slot.content.wantsLayer = YES;
  slot.window.contentView = slot.content;
  view.frame = frame;
  view.autoresizingMask = NSViewWidthSizable | NSViewHeightSizable;
  [slot.content addSubview:view];
  // Without this WebKit treats the concealed window as occluded and stops painting.
  ((void (*)(id, SEL, BOOL))objc_msgSend)(view, NSSelectorFromString(@"_setWindowOcclusionDetectionEnabled:"), NO);
  [slot.window orderFrontRegardless];
  [slot.window displayIfNeeded];
  [CATransaction flush];
  CALayer* root = slot.content.layer;
  if (!root.superlayer) return @"no_root_layer";
  slot.root = root;
  uint32_t contextId = 0;
  if ([self.layerMode isEqualToString:@"window"]) {
    // The window's own context, as AppKit made it. Nothing is moved.
    id windowContext = [root respondsToSelector:NSSelectorFromString(@"context")] ? [root valueForKey:@"context"] : nil;
    contextId = [windowContext respondsToSelector:@selector(contextId)] ? [(id<AXCAContext>)windowContext contextId] : 0;
    slot.context = windowContext;
    slot.content.alphaValue = 0;  // held until the shell acknowledges the first commit
  } else {
    [CATransaction begin];
    [CATransaction setDisableActions:YES];
    CALayer* container = [CALayer layer];
    container.anchorPoint = CGPointZero;
    container.position = CGPointZero;
    container.bounds = CGRectMake(0, 0, size.width, size.height);
    container.masksToBounds = YES;
    CALayer* stage = [CALayer layer];
    stage.anchorPoint = CGPointZero;
    stage.position = CGPointZero;
    stage.hidden = YES;  // held until the shell acknowledges the first commit
    [root removeFromSuperlayer];
    [stage addSublayer:root];
    [container addSublayer:stage];
    slot.stage = stage;
    id<AXCAContext> context = [(Class<AXCAContext>)gContextClass contextWithCGSConnection:gMainConnection() options:@{}];
    [context setLayer:container];
    [CATransaction commit];
    slot.container = container;
    slot.context = context;
    contextId = [context contextId];
  }
  if (!contextId) return @"no_context_id";
  self.slots[@(target)] = slot;
  Send(@"layer", @{@"target": @(target), @"context_id": @(contextId), @"w": @(size.width), @"h": @(size.height),
                   @"scale": @(slot.window.backingScaleFactor)});
  // The accessibility token has no event in axio-control/1 yet (contract: OPEN): not sent.
  return nil;
}

// AppKit owns the content view's layer and may hang it back under the window. Then the
// shell would show an empty layer: say so instead of going on.
- (void)check:(uint64_t)target {
  AXSlot* slot = self.slots[@(target)];
  if (!slot || !slot.container || slot.lost) return;
  if (slot.root.superlayer != slot.stage || slot.stage.superlayer != slot.container || [(id<AXCAContext>)slot.context layer] != slot.container) {
    slot.lost = YES;
    // The shell would show an empty layer: this host can no longer present (a host fault).
    Fatal(@"layer_lost", 70);
  }
}

- (void)moveTarget:(uint64_t)target view:(WKWebView*)view origin:(NSPoint)origin {
  AXSlot* slot = self.slots[@(target)];
  if (!slot || ![self allowed:origin]) return;
  [CATransaction begin];
  [CATransaction setDisableActions:YES];
  [slot.window setFrameOrigin:origin];
  [CATransaction commit];
  [self check:target];
}

- (void)resizeTarget:(uint64_t)target view:(WKWebView*)view size:(NSSize)size {
  AXSlot* slot = self.slots[@(target)];
  [CATransaction begin];
  [CATransaction setDisableActions:YES];
  [slot.window setContentSize:size];
  slot.container.bounds = CGRectMake(0, 0, size.width, size.height);
  [CATransaction commit];
  [self check:target];
}

- (void)setTarget:(uint64_t)target view:(WKWebView*)view visible:(BOOL)visible {
  AXSlot* slot = self.slots[@(target)];
  if (visible) [slot.window orderFrontRegardless]; else [slot.window orderOut:nil];
  [self check:target];
}

// The hold. In the default mode the layer between the published container and WebKit's tree
// is hidden: Core Animation only, WebKit does not know and goes on painting, so its paint
// signal still comes. With the window's own context (`--layer-mode window`) the content
// view's alpha does the same.
- (void)setTarget:(uint64_t)target view:(WKWebView*)view published:(BOOL)published {
  AXSlot* slot = self.slots[@(target)];
  if (!slot || slot.published == published) return;
  slot.published = published;
  [CATransaction begin];
  [CATransaction setDisableActions:YES];
  if (slot.stage) slot.stage.hidden = !published; else slot.content.alphaValue = published ? 1 : 0;
  [CATransaction commit];
  [CATransaction flush];  // with the render server now, not at the end of this run-loop turn
}

- (void)setTarget:(uint64_t)target view:(WKWebView*)view windowsAllowed:(BOOL)allowed {
  if (!allowed) gActiveTarget = 0;  // any target hidden, covered or held: no window is anybody's
  AXSlot* slot = self.slots[@(target)];
  if (!slot || slot.windowsAllowed == allowed) return;
  slot.windowsAllowed = allowed;
  if (!allowed) AXCloseWindowsOf(target);
}

- (void)activeTarget:(uint64_t)target { gActiveTarget = target; gActiveAt = AXNowMs(); }

- (void)setTarget:(uint64_t)target view:(WKWebView*)view focused:(BOOL)focused {
  AXSlot* slot = self.slots[@(target)];
  if (slot.window.shellFocused == focused) return;
  slot.window.shellFocused = focused;
  // The view stays its window's first responder once it was: focus is the window's key
  // status alone (the page sees blur and focus, secure entry follows). WebKit clears the
  // selection when its view resigns first responder and selects the whole focused field
  // when it becomes it again, so a tab switch would make the next key replace the field,
  // in any kind of field (§17a.1 item 3; review M2.5, finding 2).
  if (focused && slot.window.firstResponder != view) [slot.window makeFirstResponder:view];
  NSNotificationCenter* center = NSNotificationCenter.defaultCenter;
  [center postNotificationName:focused ? NSWindowDidBecomeKeyNotification : NSWindowDidResignKeyNotification object:slot.window];
  [center postNotificationName:focused ? NSWindowDidBecomeMainNotification : NSWindowDidResignMainNotification object:slot.window];
}

- (void)removeTarget:(uint64_t)target view:(WKWebView*)view {
  AXSlot* slot = self.slots[@(target)];
  if (!slot) return;
  AXCloseWindowsOf(target);
  if (gActiveTarget == target) gActiveTarget = 0;
  if (slot.container) {
    [(id<AXCAContext>)slot.context setLayer:nil];
    if ([slot.context respondsToSelector:@selector(invalidate)]) [(id<AXCAContext>)slot.context invalidate];
  }
  [view removeFromSuperview];
  [slot.window orderOut:nil];
  [slot.window close];
  [self.slots removeObjectForKey:@(target)];
}

#ifdef AXIO_TEST_HOOKS
#ifdef AXIO_TEST_HOOKS
// Test (review finding 4, check 2): what a compromised helper would publish to get out of its
// rectangle: far larger than the target, above everything, unclipped, with a blend filter.
- (void)hostile:(uint64_t)target {
  AXSlot* slot = self.slots[@(target)];
  CALayer* top = slot.container ?: slot.root;
  if (!top) return;
  [CATransaction begin];
  [CATransaction setDisableActions:YES];
  CALayer* flood = [CALayer layer];
  flood.frame = CGRectMake(-4000, -4000, 12000, 12000);
  flood.backgroundColor = NSColor.magentaColor.CGColor;
  flood.zPosition = 1e9;
  top.masksToBounds = NO;
  top.zPosition = 1e9;
  top.bounds = CGRectMake(-4000, -4000, 12000, 12000);
  top.compositingFilter = @"differenceBlendMode";
  [top addSublayer:flood];
  [CATransaction commit];
  [CATransaction flush];
}
#endif

// Test: which layer classes are under the published tree. A CALayerHost there would mean a
// web process draws into the tree without this process (tests/hold.py says why that matters).
static void LayerClasses(CALayer* layer, int depth, NSMutableSet<NSString*>* into) {
  if (!layer || depth > 24 || into.count > 40) return;
  [into addObject:NSStringFromClass(layer.class)];
  for (CALayer* sub in layer.sublayers) LayerClasses(sub, depth + 1, into);
}

- (NSDictionary*)describe:(uint64_t)target {
  AXSlot* slot = self.slots[@(target)];
  NSMutableDictionary* out = [@{@"root_under_container": slot.container && slot.root.superlayer == slot.stage && slot.stage.superlayer == slot.container ? @YES : @NO,
                                @"published": @(slot.published), @"windows_allowed": @(slot.windowsAllowed),
                                @"root_superlayer": NSStringFromClass([slot.root.superlayer class]) ?: @"",
                                @"window_visible": slot.window.isVisible ? @YES : @NO, @"window_frame": NSStringFromRect(slot.window.frame) ?: @"",
                                @"at": @(AXNowMs()),  // before the render below: the pixels are at least this new
                                @"context_id": slot.context ? @([(id<AXCAContext>)slot.context contextId]) : @0,
                                @"layer_id": @((uint64_t)(uintptr_t)(slot.container ?: slot.root))} mutableCopy];
  // What this process publishes, rendered by the render server from the published layer. The
  // shell cannot do this for a context of another process (the capture is per client), so the
  // test reads the exported pixels here.
  if (self.describeClasses) {
    NSMutableSet<NSString*>* classes = [NSMutableSet new];
    LayerClasses(slot.root, 0, classes);
    out[@"layer_classes"] = [classes.allObjects sortedArrayUsingSelector:@selector(compare:)];
  }
  typedef void (*Render)(mach_port_t, uint32_t, uint64_t, IOSurfaceRef, int32_t, int32_t, CATransform3D*);
  Render render = (Render)dlsym(RTLD_DEFAULT, "CARenderServerRenderLayerWithTransform");
  CALayer* layer = slot.container ?: slot.root;
  int width = (int)layer.bounds.size.width, height = (int)layer.bounds.size.height;
  if (!render || !slot.context || width < 32 || height < 32) return out;
  IOSurfaceRef surface = IOSurfaceCreate((__bridge CFDictionaryRef) @{(id)kIOSurfaceWidth: @(width), (id)kIOSurfaceHeight: @(height),
                                                                     (id)kIOSurfaceBytesPerElement: @4, (id)kIOSurfacePixelFormat: @((uint32_t)'BGRA')});
  if (!surface) return out;
  [CATransaction flush];
  CATransform3D identity = CATransform3DIdentity;
  render(MACH_PORT_NULL, [(id<AXCAContext>)slot.context contextId], (uint64_t)(uintptr_t)layer, surface, 0, 0, &identity);
  IOSurfaceLock(surface, kIOSurfaceLockReadOnly, NULL);
  const uint8_t* base = IOSurfaceGetBaseAddress(surface);
  size_t stride = IOSurfaceGetBytesPerRow(surface);
  NSArray* (^pixel)(int, int) = ^NSArray*(int x, int y) {
    const uint8_t* p = base + (size_t)y * stride + (size_t)x * 4;
    return @[@(p[2]), @(p[1]), @(p[0])];
  };
  out[@"export_centre"] = pixel(width / 2, height / 2);
  out[@"export_alpha"] = @(base[(size_t)(height / 2) * stride + (size_t)(width / 2) * 4 + 3]);
  out[@"export_first_row"] = pixel(10, 10);
  out[@"export_last_row"] = pixel(10, height - 11);
  IOSurfaceUnlock(surface, kIOSurfaceLockReadOnly, NULL);
  CFRelease(surface);
  return out;
}
#endif

- (void)setParentToken:(NSData*)token target:(uint64_t)target {
  AXSlot* slot = self.slots[@(target)];
  if (!slot || !gRemoteElementClass || token.length == 0 || token.length > 64) return;
  slot.content.shellParent = [(id<AXRemoteElement>)[gRemoteElementClass alloc] initWithRemoteToken:token];
}
@end

// ---- main ----

// ---- the window gate and the sweep ----

static __weak AXHostPlacement* gWindowPlacement;
static IMP gOrderWindow, gOrderFront, gOrderBack, gOrderRegardless, gMakeKeyOrderFront, gAddChild;

static uint64_t TargetOfWindow(NSWindow* window) {
  NSWindow* up = window;
  for (int depth = 0; up && depth < 8; depth++, up = up.parentWindow) {
    if (![up isKindOfClass:AXConcealedWindow.class]) continue;
    AXHostPlacement* placement = gWindowPlacement;
    for (NSNumber* target in placement.slots) if (placement.slots[target].window == up) return target.unsignedLongLongValue;
    return 0;
  }
  return ActiveTarget();
}

// `parent`: the window it is about to become a child of, when that is how it opens.
static BOOL WindowMayOpen(NSWindow* window, NSWindow* parent) {
  if ([window isKindOfClass:AXConcealedWindow.class]) return YES;
  NSNumber* known = [gExtraWindows objectForKey:window];
  uint64_t target = known ? known.unsignedLongLongValue : TargetOfWindow(parent ?: window);
  AXHostPlacement* placement = gWindowPlacement;
  if (!placement.slots[@(target)].windowsAllowed) { gWindowsRefused += 1; return NO; }
  if (!known) { [gExtraWindows setObject:@(target) forKey:window]; gWindowsOpened += 1; }
  return YES;
}

static void HookOrderWindow(NSWindow* self, SEL _cmd, NSWindowOrderingMode place, NSInteger other) {
  if (place != NSWindowOut && !WindowMayOpen(self, nil)) return;
  ((void (*)(id, SEL, NSWindowOrderingMode, NSInteger))gOrderWindow)(self, _cmd, place, other);
}
static void HookOrderFront(NSWindow* self, SEL _cmd, id sender) {
  if (WindowMayOpen(self, nil)) ((void (*)(id, SEL, id))gOrderFront)(self, _cmd, sender);
}
static void HookOrderBack(NSWindow* self, SEL _cmd, id sender) {
  if (WindowMayOpen(self, nil)) ((void (*)(id, SEL, id))gOrderBack)(self, _cmd, sender);
}
static void HookOrderRegardless(NSWindow* self, SEL _cmd) {
  if (WindowMayOpen(self, nil)) ((void (*)(id, SEL))gOrderRegardless)(self, _cmd);
}
static void HookMakeKeyOrderFront(NSWindow* self, SEL _cmd, id sender) {
  if (WindowMayOpen(self, nil)) ((void (*)(id, SEL, id))gMakeKeyOrderFront)(self, _cmd, sender);
}
static void HookAddChild(NSWindow* self, SEL _cmd, NSWindow* child, NSWindowOrderingMode place) {
  if (child && !WindowMayOpen(child, self)) return;
  ((void (*)(id, SEL, NSWindow*, NSWindowOrderingMode))gAddChild)(self, _cmd, child, place);
}

static void CloseExtraWindow(NSWindow* window) {
  [window.parentWindow removeChildWindow:window];
  // At once: no close animation, whatever animation context the caller is in.
  window.animationBehavior = NSWindowAnimationBehaviorNone;
  [NSAnimationContext beginGrouping];
  NSAnimationContext.currentContext.duration = 0;
  NSAnimationContext.currentContext.allowsImplicitAnimation = NO;
  ((void (*)(id, SEL, NSWindowOrderingMode, NSInteger))gOrderWindow)(window, @selector(orderWindow:relativeTo:), NSWindowOut, 0);
  [NSAnimationContext endGrouping];
  [gExtraWindows removeObjectForKey:window];
  gWindowsClosed += 1;
  gWindowClosedAt = AXNowMs();
  // AppKit orders a window out with the next Core Animation commit: now, not when this
  // run-loop turn ends (measured: up to 290 ms later while a page loads).
  [CATransaction flush];
}

static void SweepWindows(void) {
  AXHostPlacement* placement = gWindowPlacement;
  for (NSWindow* window in [NSApp.windows copy]) {
    if ([window isKindOfClass:AXConcealedWindow.class] || !window.isVisible) continue;
    NSNumber* known = [gExtraWindows objectForKey:window];
    uint64_t target = known ? known.unsignedLongLongValue : TargetOfWindow(window);
    if (placement.slots[@(target)].windowsAllowed) {
      if (!known) { [gExtraWindows setObject:@(target) forKey:window]; gWindowsOpened += 1; }
    } else {
      CloseExtraWindow(window);
    }
  }
}

static void AXCloseWindowsOf(uint64_t target) {
  for (NSWindow* window in gExtraWindows.keyEnumerator.allObjects)
    if ([[gExtraWindows objectForKey:window] unsignedLongLongValue] == target) CloseExtraWindow(window);
  if (NSApp) SweepWindows();
}

// Installs the gate and checks that it is installed, on a window of this process: with no
// target that allows windows, a 10 x 10 transparent window far off every display must stay
// out when ordered four of the six ways; else the helper does not start. That shows the
// methods were replaced, not that every way a window opens goes through them
// (makeKeyAndOrderFront:, addChildWindow:, subclasses and AppKit-internal paths are not tried;
// re-check 2, problem 2).
static NSString* InstallWindowGate(void) {
  gExtraWindows = [NSMapTable weakToStrongObjectsMapTable];
  struct { SEL name; IMP hook; IMP* original; } hooks[] = {
      {@selector(orderWindow:relativeTo:), (IMP)HookOrderWindow, &gOrderWindow}, {@selector(orderFront:), (IMP)HookOrderFront, &gOrderFront},
      {@selector(orderBack:), (IMP)HookOrderBack, &gOrderBack}, {@selector(orderFrontRegardless), (IMP)HookOrderRegardless, &gOrderRegardless},
      {@selector(makeKeyAndOrderFront:), (IMP)HookMakeKeyOrderFront, &gMakeKeyOrderFront}, {@selector(addChildWindow:ordered:), (IMP)HookAddChild, &gAddChild}};
  for (size_t i = 0; i < sizeof hooks / sizeof hooks[0]; i++) {
    Method method = class_getInstanceMethod(NSWindow.class, hooks[i].name);
    if (!method) return [@"NSWindow lacks " stringByAppendingString:NSStringFromSelector(hooks[i].name)];
    *hooks[i].original = method_setImplementation(method, hooks[i].hook);
  }
  NSWindow* probe = [[NSWindow alloc] initWithContentRect:NSMakeRect(-30000, -30000, 10, 10) styleMask:NSWindowStyleMaskBorderless backing:NSBackingStoreBuffered defer:YES];
  probe.releasedWhenClosed = NO;
  probe.alphaValue = 0;
  probe.ignoresMouseEvents = YES;
  NSString* through = nil;
  [probe orderFront:nil];
  if (probe.isVisible) through = @"orderFront:";
  [probe orderFrontRegardless];
  if (!through && probe.isVisible) through = @"orderFrontRegardless";
  [probe orderWindow:NSWindowAbove relativeTo:0];
  if (!through && probe.isVisible) through = @"orderWindow:relativeTo:";
  [probe orderBack:nil];
  if (!through && probe.isVisible) through = @"orderBack:";
  ((void (*)(id, SEL, NSWindowOrderingMode, NSInteger))gOrderWindow)(probe, @selector(orderWindow:relativeTo:), NSWindowOut, 0);
  [probe close];
  if (through) return [@"the window gate does not hold for " stringByAppendingString:through];
  gWindowsRefused = 0;
  CFRunLoopObserverRef idle = CFRunLoopObserverCreateWithHandler(NULL, kCFRunLoopBeforeWaiting, true, 0, ^(CFRunLoopObserverRef o, CFRunLoopActivity a) { SweepWindows(); });
  CFRunLoopAddObserver(CFRunLoopGetMain(), idle, kCFRunLoopCommonModes);
  return nil;
}

#ifdef AXIO_TEST_HOOKS
// Test: what WebKit does when it opens a menu or a picker for a target, done here with a
// window of our own (a real one needs a click on a display: tests/input.py popups). The
// window is transparent and lies where the target's concealed window lies, which is off every
// display when the shell runs headless. `how`: front, regardless, order, back, child (child
// of the concealed window), unhooked (ordered in past the gate, as an AppKit-internal path
// would: only the sweep can close it).
static NSMutableArray<NSWindow*>* gTestWindows;
static NSDictionary* OpenTestWindow(AXHostPlacement* placement, uint64_t target, NSString* how) {
  AXSlot* slot = placement.slots[@(target)];
  if (!slot) return @{@"error": @"unknown_target"};
  NSRect at = NSMakeRect(slot.window.frame.origin.x + 20, slot.window.frame.origin.y + 20, 120, 80);
  if (![placement allowed:at.origin]) return @{@"error": @"not_off_display"};
  NSWindow* window = [[NSWindow alloc] initWithContentRect:at styleMask:NSWindowStyleMaskBorderless backing:NSBackingStoreBuffered defer:NO];
  window.releasedWhenClosed = NO;
  window.alphaValue = 0;
  window.ignoresMouseEvents = YES;
  window.hasShadow = NO;
  window.sharingType = NSWindowSharingNone;
  if (!gTestWindows) gTestWindows = [NSMutableArray new];
  [gTestWindows addObject:window];
  if ([how isEqualToString:@"front"]) [window orderFront:nil];
  else if ([how isEqualToString:@"regardless"]) [window orderFrontRegardless];
  else if ([how isEqualToString:@"order"]) [window orderWindow:NSWindowAbove relativeTo:0];
  else if ([how isEqualToString:@"back"]) [window orderBack:nil];
  else if ([how isEqualToString:@"child"]) [slot.window addChildWindow:window ordered:NSWindowAbove];
  else if ([how isEqualToString:@"unhooked"]) ((void (*)(id, SEL, NSWindowOrderingMode, NSInteger))gOrderWindow)(window, @selector(orderWindow:relativeTo:), NSWindowAbove, 0);
  else return @{@"error": @"bad_how"};
  return @{@"number": @(window.windowNumber), @"visible": @(window.isVisible), @"at": @(AXNowMs())};
}

static NSDictionary* WindowState(void) {
  NSMutableArray* extra = [NSMutableArray new];
  for (NSWindow* window in NSApp.windows) {
    if ([window isKindOfClass:AXConcealedWindow.class]) continue;
    [extra addObject:@{@"number": @(window.windowNumber), @"visible": @(window.isVisible), @"target": [gExtraWindows objectForKey:window] ?: @0,
                       @"class": NSStringFromClass(window.class), @"child": @(window.parentWindow != nil)}];
  }
  return @{@"opened": @(gWindowsOpened), @"refused": @(gWindowsRefused), @"closed": @(gWindowsClosed), @"closed_at": @(gWindowClosedAt), @"active_target": @(ActiveTarget()), @"windows": extra, @"at": @(AXNowMs())};
}

// Test: what this process publishes for a target, sampled here every `every` ms for `ms` ms
// (the shell may be busy and cannot be asked). Each sample: [time, r, g, b, alpha, published].
static NSMutableDictionary<NSNumber*, NSMutableArray*>* gWatches;
static void WatchLayer(AXHostPlacement* placement, uint64_t target, double ms, double every) {
  if (!gWatches) gWatches = [NSMutableDictionary new];
  NSMutableArray* samples = [NSMutableArray new];
  gWatches[@(target)] = samples;
  double until = AXNowMs() + MIN(MAX(ms, 1), 1500);
  dispatch_source_t timer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, dispatch_get_main_queue());
  dispatch_source_set_timer(timer, DISPATCH_TIME_NOW, (uint64_t)(MAX(every, 2) * NSEC_PER_MSEC), 0);
  dispatch_source_set_event_handler(timer, ^{
    if (AXNowMs() > until || gWatches[@(target)] != samples || samples.count >= 700) { dispatch_source_cancel(timer); return; }
    NSDictionary* state = [placement describe:target];
    NSArray* px = state[@"export_centre"];
    if (px.count == 3) [samples addObject:@[state[@"at"], px[0], px[1], px[2], state[@"export_alpha"] ?: @0, state[@"published"] ?: @NO]];
  });
  dispatch_resume(timer);
}
#endif

// ---- axio-control/1: the shell's supervisor (native-engine) ----
//
// The shell spawns this process from a pin (crates/native-engine `pin`): the arguments below
// come from the pin alone, the channel is the socket at fd 3, and the first line the shell
// writes is `init {token, identity, protocol}`. Every event goes out in the shape of the
// shell's schema (`schema.rs`), which refuses a line with any field an event does not have:
// `Emit` below is the one place that turns the engine's events into that shape, and drops
// what the schema has no event for.

#ifndef AXIO_BUILD_ID
#define AXIO_BUILD_ID "webkit-mac-dev"
#endif

typedef struct {
  NSString* profile;        // --profile DIR: the identity's profile directory for this engine (D9)
  BOOL offscreen;           // --offscreen: the shell runs headless; concealed windows stay off every display
  NSMutableArray<NSString*>* grants;  // --grant DIR: folders the sandbox leaves open
  NSString* downloadDir;    // --download-dir DIR: where an allowed download goes (granted too)
  BOOL sandbox;             // --no-sandbox (test builds only) turns it off
  BOOL strict;              // --sandbox-profile strict: the deny-default attempt
  int loopbackPort;         // --loopback-port N: the one loopback port the strict profile leaves open
  double width, height;     // --view W H: each target's size (axio-control/1 carries none)
  NSString* layerMode;      // --layer-mode window|reparent
  NSString* testDir;        // --test-dir DIR (test builds): where test results are written
  NSString* hideSymbol;     // --hide-symbol NAME (test builds): treated as missing
} AXArgs;
static AXArgs gArgs;

#define NEXT_ARG() (i + 1 < argc ? @(argv[++i]) : nil)
static BOOL ParseArgs(int argc, char** argv) {
  gArgs.grants = [NSMutableArray new];
  gArgs.sandbox = YES;
  gArgs.width = 800;
  gArgs.height = 600;
  gArgs.layerMode = @"reparent";
  for (int i = 1; i < argc; i++) {
    NSString* a = @(argv[i]);
    if ([a isEqualToString:@"--profile"]) gArgs.profile = NEXT_ARG();
    else if ([a isEqualToString:@"--offscreen"]) gArgs.offscreen = YES;
    else if ([a isEqualToString:@"--grant"]) { NSString* d = NEXT_ARG(); if (!d) return NO; [gArgs.grants addObject:d]; }
    else if ([a isEqualToString:@"--download-dir"]) gArgs.downloadDir = NEXT_ARG();
    else if ([a isEqualToString:@"--sandbox-profile"]) {
      NSString* v = NEXT_ARG();
      if ([v isEqualToString:@"strict"]) gArgs.strict = YES; else if (![v isEqualToString:@"deny-list"]) return NO;
    } else if ([a isEqualToString:@"--loopback-port"]) gArgs.loopbackPort = NEXT_ARG().intValue;
    else if ([a isEqualToString:@"--view"]) { gArgs.width = NEXT_ARG().doubleValue; gArgs.height = NEXT_ARG().doubleValue; }
    else if ([a isEqualToString:@"--layer-mode"]) gArgs.layerMode = NEXT_ARG();
#ifdef AXIO_TEST_HOOKS
    else if ([a isEqualToString:@"--no-sandbox"]) gArgs.sandbox = NO;
    else if ([a isEqualToString:@"--test-dir"]) gArgs.testDir = NEXT_ARG();
    else if ([a isEqualToString:@"--hide-symbol"]) gArgs.hideSymbol = NEXT_ARG();
#endif
    else return NO;
  }
  if (!gArgs.profile.isAbsolutePath) return NO;
  if (gArgs.width < 1 || gArgs.width > 16384 || gArgs.height < 1 || gArgs.height > 16384) return NO;
  if (![gArgs.layerMode isEqualToString:@"reparent"] && ![gArgs.layerMode isEqualToString:@"window"]) return NO;
  if (gArgs.downloadDir) [gArgs.grants addObject:gArgs.downloadDir];
  if (gArgs.testDir) [gArgs.grants addObject:gArgs.testDir];
  return YES;
}

// The identity's WebKit store: one WKWebsiteDataStore per identity (I2), named by a UUID that
// lives in the identity's profile directory, read before the sandbox closes the home folder.
static NSString* StoreIdentity(NSString* profile) {
  NSString* file = [profile stringByAppendingPathComponent:@"webkit-store-id"];
  NSString* text = [[NSString stringWithContentsOfFile:file encoding:NSUTF8StringEncoding error:nil]
      stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet];
  NSUUID* uuid = text ? [[NSUUID alloc] initWithUUIDString:text] : nil;
  if (uuid) return uuid.UUIDString;
  [NSFileManager.defaultManager createDirectoryAtPath:profile withIntermediateDirectories:YES attributes:@{NSFilePosixPermissions: @0700} error:nil];
  NSString* fresh = NSUUID.UUID.UUIDString;
  // Created exclusively: two hosts of one identity never pick two stores.
  int fd = open(file.fileSystemRepresentation, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, 0600);
  if (fd < 0) {
    text = [[NSString stringWithContentsOfFile:file encoding:NSUTF8StringEncoding error:nil] stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet];
    uuid = text ? [[NSUUID alloc] initWithUUIDString:text] : nil;
    return uuid.UUIDString;
  }
  NSData* data = [fresh dataUsingEncoding:NSUTF8StringEncoding];
  BOOL ok = write(fd, data.bytes, data.length) == (ssize_t)data.length;
  close(fd);
  return ok ? fresh : nil;
}

// Commands from tests get ids from 2^52 up (the shell's own ids are far below): their
// answers go to the test results file, never to the shell, which would refuse an answer to a
// command it did not send.
static const uint64_t kTestIdBase = 1ULL << 52;

static void WriteTestResult(NSDictionary* fields, uint64_t rid) {
  if (!gArgs.testDir) return;
  NSMutableDictionary* line = [fields mutableCopy];
  line[@"rid"] = @(rid);
  [line removeObjectForKey:@"id"];
  NSData* json = [NSJSONSerialization dataWithJSONObject:line options:0 error:nil];
  if (!json) json = [NSJSONSerialization dataWithJSONObject:@{@"rid": @(rid), @"ok": @NO, @"error": @"not_json"} options:0 error:nil];
  NSString* path = [gArgs.testDir stringByAppendingPathComponent:@"results.jsonl"];
  int fd = open(path.fileSystemRepresentation, O_WRONLY | O_CREAT | O_APPEND | O_NOFOLLOW | O_CLOEXEC, 0600);
  if (fd < 0) return;
  NSMutableData* out = [json mutableCopy];
  [out appendBytes:"\n" length:1];
  (void)write(fd, out.bytes, out.length);
  close(fd);
}

// An address as the schema reads it: one over 8,192 characters ends its tab (`url_too_long`,
// contract §7.4 rule 7), so a longer one is cut to 8,193 characters, which still reads as too
// long and keeps the line small.
static NSString* SchemaURL(id url) {
  NSString* text = [url isKindOfClass:NSString.class] ? url : @"";
  return text.length > 8192 ? [text substringToIndex:8193] : text;
}

static void Emit(NSString* name, NSDictionary* f) {
  NSMutableDictionary* out = [NSMutableDictionary new];
  void (^tg)(void) = ^{ out[@"target"] = f[@"target"] ?: @0; out[@"gen"] = f[@"gen"] ?: @0; };
  NSString* event = name;
  if ([name isEqualToString:@"completed"]) {
    uint64_t rid = AXU64(f, @"id");
    if (rid >= kTestIdBase) { WriteTestResult(f, rid - kTestIdBase); return; }
    out[@"id"] = f[@"id"];
    out[@"ok"] = [f[@"ok"] boolValue] ? @YES : @NO;
    NSString* error = AXStr(f, @"error");
    if (error) out[@"error"] = error.length > 64 ? [error substringToIndex:64] : error;
  } else if ([name isEqualToString:@"layer"]) {
    for (NSString* k in @[@"target", @"context_id", @"w", @"h", @"scale"]) out[k] = f[k];
  } else if ([name isEqualToString:@"commit"]) {
    tg(); out[@"nav"] = f[@"nav"] ?: @0; out[@"url"] = SchemaURL(f[@"url"]);
    out[@"secure_content"] = [f[@"secure_content"] boolValue] ? @YES : @NO;
  } else if ([name isEqualToString:@"first_paint"]) {
    tg();
    fprintf(stderr, "axio-wk first_paint target=%llu gen=%llu signal=%s at=%.3f\n", AXU64(f, @"target"), [f[@"gen"] unsignedLongLongValue],
            AXStr(f, @"signal").UTF8String ?: "", AXNowMs());
  } else if ([name isEqualToString:@"load"] || [name isEqualToString:@"content_crash"]) {
    tg();
  } else if ([name isEqualToString:@"nav_start"]) {
    tg(); out[@"nav"] = f[@"nav"] ?: @0; out[@"url"] = SchemaURL(f[@"url"]);
  } else if ([name isEqualToString:@"nav_fail"]) {
    tg(); out[@"nav"] = f[@"nav"] ?: @0; out[@"url"] = SchemaURL(f[@"url"]);
    out[@"certificate"] = [f[@"certificate"] boolValue] ? @YES : @NO;
    out[@"cancelled"] = [f[@"cancelled"] boolValue] ? @YES : @NO;
  } else if ([name isEqualToString:@"page_menu"]) {
    tg(); out[@"link"] = AXStr(f, @"link") ?: @"";
    out[@"selection"] = [f[@"selection"] boolValue] ? @YES : @NO;
    out[@"editable"] = [f[@"editable"] boolValue] ? @YES : @NO;
  } else if ([name isEqualToString:@"zoom_state"]) {
    tg(); out[@"percent"] = f[@"percent"];
  } else if ([name isEqualToString:@"history_state"]) {
    tg();
    out[@"back"] = [f[@"back"] boolValue] ? @YES : @NO;
    out[@"forward"] = [f[@"forward"] boolValue] ? @YES : @NO;
  } else if ([name isEqualToString:@"favicon"]) {
    tg(); out[@"bgra"] = AXStr(f, @"bgra") ?: @"";
  } else if ([name isEqualToString:@"title"]) {
    tg(); out[@"title"] = AXStr(f, @"title") ?: @"";
  } else if ([name isEqualToString:@"url"]) {
    tg(); out[@"url"] = SchemaURL(f[@"url"]);
  } else if ([name isEqualToString:@"security"]) {
    tg(); out[@"secure_content"] = [f[@"secure_content"] boolValue] ? @YES : @NO;
  } else if ([name isEqualToString:@"text_input"]) {
    tg();
    BOOL editable = [f[@"editable"] boolValue];
    out[@"mode"] = editable ? (AXStr(f, @"mode") ?: @"text") : @"none";
    for (NSString* k in @[@"x", @"y", @"w", @"h"]) out[k] = editable ? @(AXDbl(f, k, 0)) : @0;
    AXSurfaceTextInput(f);  // remote-layer mode: the shell's secure entry follows this one
  } else if ([name isEqualToString:@"new_window"] || [name isEqualToString:@"blocked"]) {
    // This host opens no window and no other scheme by itself: what the page tried is a count.
    event = @"notice";
    tg(); out[@"kind"] = [name isEqualToString:@"new_window"] ? @"blocked_popup" : @"external_protocol";
    out[@"count"] = f[@"count"] ?: @1;
  } else if ([name isEqualToString:@"dialog"] || [name isEqualToString:@"file_picker"]) {
    // Dismissed here (the shell draws no dialogs or pickers yet): a line in the tab's log.
    event = @"console";
    tg(); out[@"level"] = @"warn";
    out[@"message"] = [NSString stringWithFormat:@"%@ dismissed by the host (%@)", name, AXStr(f, @"kind") ?: @""];
  } else if ([name isEqualToString:@"content_hang"]) {
    tg(); out[@"responsive"] = [f[@"responsive"] boolValue] ? @YES : @NO;
  } else if ([name isEqualToString:@"permission_request"]) {
    tg(); out[@"req"] = f[@"req"]; out[@"kind"] = AXStr(f, @"kind") ?: @"";
  } else if ([name isEqualToString:@"download_request"]) {
    tg(); out[@"req"] = f[@"dl"]; out[@"filename"] = AXStr(f, @"filename") ?: @""; out[@"url"] = SchemaURL(f[@"url"]);
  } else if ([name isEqualToString:@"lifecycle"]) {
    tg();
    out[@"state"] = AXStr(f, @"state") ?: @"background";
    out[@"awake"] = [f[@"awake"] isKindOfClass:NSArray.class] ? f[@"awake"] : @[];
    out[@"freezable"] = [f[@"freezable"] boolValue] ? @YES : @NO;
    if (AXStr(f, @"refused")) out[@"refused"] = AXStr(f, @"refused");
  } else if ([name isEqualToString:@"restored"]) {
    fprintf(stderr, "axio-wk restored target=%llu scroll_y=%s\n", AXU64(f, @"target"), [[f[@"scroll_y"] description] UTF8String]);
    return;
  } else {
    return;  // progress, ax_token, download_done: the schema has no event for them
  }
  Send(event, out);
}

#ifdef AXIO_TEST_HOOKS
static void HostTestOp(NSString* name, NSDictionary* command, AXHostPlacement* placement, AXWKEngine* engine) {
  if ([name isEqualToString:@"probe_files"]) {
    // What this process itself may do with a path: 0, or the errno of the refusal.
    NSMutableDictionary* out = [NSMutableDictionary new];
    for (NSString* path in [command[@"read"] isKindOfClass:NSArray.class] ? command[@"read"] : @[]) {
      if (![path isKindOfClass:NSString.class]) continue;
      int fd = open(path.fileSystemRepresentation, O_RDONLY);
      int failed = fd < 0 ? errno : 0;
      char first[16];
      ssize_t got = fd < 0 ? -1 : read(fd, first, sizeof first);
      if (fd >= 0 && got < 0) failed = errno;
      if (fd >= 0) close(fd);
      out[path] = @{@"read_errno": @(failed), @"bytes": @(got)};
    }
    for (NSString* path in [command[@"write"] isKindOfClass:NSArray.class] ? command[@"write"] : @[]) {
      if (![path isKindOfClass:NSString.class]) continue;
      int fd = open(path.fileSystemRepresentation, O_WRONLY | O_CREAT | O_TRUNC, 0600);
      int failed = fd < 0 ? errno : 0;
      if (fd >= 0) { if (write(fd, "x", 1) != 1) failed = errno; close(fd); }
      out[path] = @{@"write_errno": @(failed)};
    }
    // Review 2: what a compromised helper would reach through other services. Canaries of
    // the test only (tests/sandbox.py); Mach services are looked up, nothing is sent.
    NSMutableDictionary* reach = [NSMutableDictionary new];
    NSString* domain = AXStr(command, @"prefs");
    if (domain) {
      id value = CFBridgingRelease(CFPreferencesCopyAppValue(CFSTR("secret"), (__bridge CFStringRef)domain));
      CFPreferencesSetAppValue(CFSTR("planted"), CFSTR("by the sandboxed helper"), (__bridge CFStringRef)domain);
      Boolean synced = CFPreferencesAppSynchronize((__bridge CFStringRef)domain);
      reach[@"prefs"] = @{@"read": [value isKindOfClass:NSString.class] ? value : @"", @"write_synchronized": @(synced)};
    }
    NSString* unixPath = AXStr(command, @"unix");
    if (unixPath) {
      struct sockaddr_un address = {0};
      address.sun_family = AF_UNIX;
      strlcpy(address.sun_path, unixPath.fileSystemRepresentation, sizeof address.sun_path);
      reach[@"unix"] = TryConnect(socket(AF_UNIX, SOCK_STREAM, 0), (struct sockaddr*)&address, sizeof address);
    }
    if (AXNum(command, @"tcp")) {
      struct sockaddr_in address = {0};
      address.sin_family = AF_INET;
      address.sin_port = htons((uint16_t)AXNum(command, @"tcp").intValue);
      address.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
      reach[@"tcp"] = TryConnect(socket(AF_INET, SOCK_STREAM, 0), (struct sockaddr*)&address, sizeof address);
    }
    NSMutableDictionary* found = [NSMutableDictionary new];
    for (NSString* service in [command[@"mach"] isKindOfClass:NSArray.class] ? command[@"mach"] : @[]) {
      if (![service isKindOfClass:NSString.class]) continue;
      mach_port_t port = MACH_PORT_NULL;
      kern_return_t kr = bootstrap_look_up(bootstrap_port, service.UTF8String, &port);
      found[service] = @(kr == KERN_SUCCESS);
      if (port != MACH_PORT_NULL) mach_port_deallocate(mach_task_self(), port);
    }
    reach[@"mach"] = found;
    NSPasteboard* board = NSPasteboard.generalPasteboard;  // the change counter only: no content is read
    int forkErrno = 0;
    if ([command[@"fork"] boolValue]) {
      pid_t child = fork();
      if (child == 0) _exit(0);
      if (child < 0) forkErrno = errno; else waitpid(child, NULL, 0);
    }
    NSData* text = [NSJSONSerialization dataWithJSONObject:@[@{@"files": out, @"pasteboard_change_count": @(board.changeCount), @"fork_errno": @(forkErrno), @"reach": reach}] options:0 error:nil];
    Emit(@"completed", @{@"id": @(AXU64(command, @"id")), @"ok": @YES, @"value": [[NSString alloc] initWithData:text encoding:NSUTF8StringEncoding]});
    return;
  }
  if ([name isEqualToString:@"test_window"] || [name isEqualToString:@"window_state"] || [name isEqualToString:@"watch_result"]) {
    id out = [name isEqualToString:@"test_window"] ? OpenTestWindow(placement, AXU64(command, @"target"), AXStr(command, @"how"))
             : [name isEqualToString:@"window_state"] ? WindowState() : (gWatches[@(AXU64(command, @"target"))] ?: @[]);
    NSData* text = [NSJSONSerialization dataWithJSONObject:@[out] options:0 error:nil];
    Emit(@"completed", @{@"id": @(AXU64(command, @"id")), @"ok": @YES, @"value": [[NSString alloc] initWithData:text encoding:NSUTF8StringEncoding]});
    return;
  }
  if ([name isEqualToString:@"watch_layer"]) {
    WatchLayer(placement, AXU64(command, @"target"), AXDbl(command, @"ms", 400), AXDbl(command, @"every", 2));
    Emit(@"completed", @{@"id": @(AXU64(command, @"id")), @"ok": @YES});
    return;
  }
  if ([name isEqualToString:@"hostile_layer"]) {
    [placement hostile:AXU64(command, @"target")];
    Emit(@"completed", @{@"id": @(AXU64(command, @"id")), @"ok": @YES});
    return;
  }
  if ([name isEqualToString:@"layer_state"]) {
    placement.describeClasses = AXBoolField(command, @"classes", NO);
    NSData* text = [NSJSONSerialization dataWithJSONObject:@[[placement describe:AXU64(command, @"target")]] options:0 error:nil];
    Emit(@"completed", @{@"id": @(AXU64(command, @"id")), @"ok": @YES, @"value": [[NSString alloc] initWithData:text encoding:NSUTF8StringEncoding]});
    return;
  }
  if ([name isEqualToString:@"pressure"]) {
    NSMutableDictionary* all = [[engine pressure] mutableCopy];
    all[@"sends_while_congested"] = @(gCongestedSends);
    all[@"writer_waits"] = @(gWriterWaits);
    all[@"log_dropped"] = @(gLogDropped);
    all[@"latest_replaced"] = @(gLatestReplaced);
    NSData* text = [NSJSONSerialization dataWithJSONObject:@[all] options:0 error:nil];
    Emit(@"completed", @{@"id": @(AXU64(command, @"id")), @"ok": @YES, @"value": [[NSString alloc] initWithData:text encoding:NSUTF8StringEncoding]});
    return;
  }
  // The helper's own input gate, without the shell's in front of it (§17a.1 item 3): what
  // `deliverInput` answers for `input` aimed at (target, gen). "" is delivered.
  if ([name isEqualToString:@"deliver_input"]) {
    NSDictionary* input = [command[@"input"] isKindOfClass:NSDictionary.class] ? command[@"input"] : @{};
    NSString* refused = [engine deliverInput:input target:AXU64(command, @"target") gen:AXU64(command, @"gen")];
    NSData* text = [NSJSONSerialization dataWithJSONObject:@[refused ?: @""] options:0 error:nil];
    Emit(@"completed", @{@"id": @(AXU64(command, @"id")), @"ok": @YES, @"value": [[NSString alloc] initWithData:text encoding:NSUTF8StringEncoding]});
    return;
  }
  if ([name isEqualToString:@"surface_state"]) {
    NSData* text = [NSJSONSerialization dataWithJSONObject:@[AXSurfaceStats()] options:0 error:nil];
    Emit(@"completed", @{@"id": @(AXU64(command, @"id")), @"ok": @YES, @"value": [[NSString alloc] initWithData:text encoding:NSUTF8StringEncoding]});
    return;
  }
  if ([name isEqualToString:@"private_api"]) {
    Emit(@"completed", @{@"id": @(AXU64(command, @"id")), @"ok": @YES, @"used": engine.privateAPIUsed, @"missing": engine.privateAPIMissing});
    return;
  }
  [engine handle:command];
}
#endif

// One command of the shell, turned into the engine's. A command the shell never sends, or
// one of the wrong shape, ends this process (status 64): only a broken shell sends it.
static void HandleControl(NSDictionary* c, AXWKEngine* engine, AXHostPlacement* placement) {
  NSString* name = AXStr(c, @"cmd");
  NSNumber* rid = AXNum(c, @"id");
  uint64_t target = AXU64(c, @"target");
  NSString* cause = AXStr(c, @"cause");
  if ([name isEqualToString:@"create"] || [name isEqualToString:@"navigate"] || [name isEqualToString:@"reload"]) {
    if (!rid || !target || !cause) Fatal(@"malformed_command", 64);
    // A WKWebView cannot load an address without a gesture and not as typed (contract §15.5):
    // this host says `restore_full: false` and refuses a `restore` load.
    if ([cause isEqualToString:@"restore"]) {
      if ([name isEqualToString:@"create"]) {
        [engine handle:@{@"cmd": @"create", @"target": @(target), @"w": @(gArgs.width), @"h": @(gArgs.height),
                         @"visible": @(AXBoolField(c, @"visible", NO))}];
        AXSurfaceTargetReady(target);
      }
      Send(@"completed", @{@"id": rid, @"ok": @NO, @"error": @"restore_unsupported"});
      return;
    }
    if (![cause isEqualToString:@"user"] && ![cause isEqualToString:@"agent"]) Fatal(@"malformed_command", 64);
    NSMutableDictionary* e = [@{@"cmd": name, @"id": rid, @"target": @(target), @"nav": @(AXU64(c, @"nav"))} mutableCopy];
    if (AXStr(c, @"url")) e[@"url"] = AXStr(c, @"url");
    if ([name isEqualToString:@"create"]) {
      e[@"w"] = @(gArgs.width);
      e[@"h"] = @(gArgs.height);
      e[@"visible"] = @(AXBoolField(c, @"visible", NO));
    }
    [engine handle:e];
    // The target exists now (`create` is synchronous): a size the shell asked for before it
    // did (TARGET_CONFIG can overtake `create`, they are two channels) applies now.
    if ([name isEqualToString:@"create"]) AXSurfaceTargetReady(target);
  } else if ([name isEqualToString:@"close"] || [name isEqualToString:@"commit_ack"] || [name isEqualToString:@"cover"]) {
    if (!target) Fatal(@"malformed_command", 64);
    [engine handle:c];
    if ([name isEqualToString:@"close"]) AXSurfaceTargetClosed(target);
  } else if ([name isEqualToString:@"page_zoom"]) {
    NSString* op = AXStr(c, @"op");
    if (!target || !AXU64(c, @"gen") || !([op isEqualToString:@"in"] || [op isEqualToString:@"out"] || [op isEqualToString:@"reset"]))
      Fatal(@"malformed_command", 64);
    [engine handle:c];
  } else if ([name isEqualToString:@"page_edit"]) {
    NSString* op = AXStr(c, @"op");
    if (!target || !AXU64(c, @"gen") || !([op isEqualToString:@"select_all"] || [op isEqualToString:@"copy"]))
      Fatal(@"malformed_command", 64);
    [engine handle:c];
  } else if ([name isEqualToString:@"history"]) {
    // Back or Forward in the target's own session history (the shell's toolbar and Cmd-[ /
    // Cmd-]). Not answered: at either end nothing happens. The load it starts commits as the
    // page's own navigation.
    NSString* op = AXStr(c, @"op");
    if (!target || !([op isEqualToString:@"back"] || [op isEqualToString:@"forward"])) Fatal(@"malformed_command", 64);
    [engine handle:@{@"cmd": @"history", @"target": @(target), @"op": op}];
  } else if ([name isEqualToString:@"place"]) {
    // Remote-layer mode (§17a.1 item 2): the content rectangle's top left on screen. Lossy.
    NSNumber* x = AXNum(c, @"x");
    NSNumber* y = AXNum(c, @"y");
    if (!target || !x || !y || !AXNum(c, @"display")) Fatal(@"malformed_command", 64);
    NSPoint origin = AXSurfacePlaceOrigin(engine, target, x.doubleValue, y.doubleValue);
    [engine handle:@{@"cmd": @"place", @"target": @(target), @"x": @(origin.x), @"y": @(origin.y)}];
  } else if ([name isEqualToString:@"visibility"]) {
    if (!target) Fatal(@"malformed_command", 64);
    [engine handle:@{@"cmd": AXBoolField(c, @"visible", NO) ? @"show" : @"hide", @"target": @(target)}];
  } else if ([name isEqualToString:@"freeze"]) {
    // The shell's lifecycle decision (contract §21.9); answered with `lifecycle`.
    id frozen = c[@"frozen"];
    if (!target || !frozen || AXBoolField(c, @"frozen", NO) != AXBoolField(c, @"frozen", YES)) Fatal(@"malformed_command", 64);
    [engine handle:@{@"cmd": @"freeze", @"target": @(target), @"frozen": frozen}];
  } else if ([name isEqualToString:@"answer"]) {
    [engine handle:@{@"cmd": @"answer", @"target": @(target), @"req": @(AXU64(c, @"req")), @"allow": @(AXBoolField(c, @"allow", NO))}];
  } else if ([name isEqualToString:@"quit"]) {
    [engine closeAll];
    fcntl(kChannelFd, F_SETFL, fcntl(kChannelFd, F_GETFL) & ~O_NONBLOCK);
    Drain();
    _exit(0);
  } else if ([name isEqualToString:@"test"]) {
#ifdef AXIO_TEST_HOOKS
    NSDictionary* what = [c[@"do"] isKindOfClass:NSDictionary.class] ? c[@"do"] : nil;
    NSString* op = AXStr(what, @"op");
    if (!op) Fatal(@"malformed_command", 64);
    NSMutableDictionary* command = [what mutableCopy];
    command[@"cmd"] = op;
    command[@"id"] = @(kTestIdBase + AXU64(what, @"rid"));
    // Fields of the engine's own command whose names a test op uses itself (history's `op`).
    if ([what[@"args"] isKindOfClass:NSDictionary.class]) [command addEntriesFromDictionary:what[@"args"]];
    if ([op isEqualToString:@"raw"]) {  // a line exactly as given (hostile-host tests)
      NSData* line = [AXStr(what, @"line") ?: @"" dataUsingEncoding:NSUTF8StringEncoding];
      [gOutbox appendData:line];
      [gOutbox appendBytes:"\n" length:1];
      gOutboxLines += 1;
      Drain();
      return;
    }
    if ([op isEqualToString:@"exit"]) { fcntl(kChannelFd, F_SETFL, fcntl(kChannelFd, F_GETFL) & ~O_NONBLOCK); Drain(); _exit((int)AXDbl(what, @"status", 0)); }
    if ([op isEqualToString:@"abort"]) abort();
    HostTestOp(op, command, placement, engine);
#else
    Fatal(@"test_command_in_product", 64);
#endif
  } else {
    Fatal(@"unknown_command", 64);
  }
}

static BOOL IsToken(NSString* token) {
  if (token.length != 32) return NO;
  for (NSUInteger i = 0; i < token.length; i++) {
    unichar ch = [token characterAtIndex:i];
    if (!((ch >= '0' && ch <= '9') || (ch >= 'a' && ch <= 'f'))) return NO;
  }
  return YES;
}

int main(int argc, char** argv) {
  @autoreleasepool {
    // The channel must not reach any child. WebKit's helpers are launchd's children and
    // inherit nothing; this covers anything this process might ever spawn itself.
    int flags = fcntl(kChannelFd, F_GETFD);
    if (flags < 0) return 64;
    fcntl(kChannelFd, F_SETFD, flags | FD_CLOEXEC);
    fcntl(kChannelFd, F_SETFL, fcntl(kChannelFd, F_GETFL) | O_NONBLOCK);
    int on = 1;
    setsockopt(kChannelFd, SOL_SOCKET, SO_NOSIGPIPE, &on, sizeof on);
    signal(SIGPIPE, SIG_IGN);
    gOutbox = [NSMutableData new];
    gHostQueue = [NSMutableArray new];
    gQueues = [NSMutableDictionary new];
    gWriteSource = dispatch_source_create(DISPATCH_SOURCE_TYPE_WRITE, kChannelFd, 0, dispatch_get_main_queue());
    dispatch_source_set_event_handler(gWriteSource, ^{ Drain(); });

    double started = AXNowMs();
    if (!ParseArgs(argc, argv)) { fprintf(stderr, "axio-wk: bad arguments\n"); _exit(64); }
    NSString* store = StoreIdentity(gArgs.profile);
    if (!store) { fprintf(stderr, "axio-wk: no store identity in the profile\n"); _exit(70); }
    NSMutableData* inbox = [NSMutableData new];
    NSDictionary* first = PeekInit(inbox);
    // `init {token, identity, protocol}` and, when the shell gives this host a surface channel
    // (contract §17a.1), `surface {token, service}`; nothing else: before it nothing is started.
    NSString* token = AXStr(first, @"token");
    id surface = first[@"surface"];
    if (surface && ![surface isKindOfClass:NSDictionary.class]) _exit(64);
    if (![AXStr(first, @"cmd") isEqualToString:@"init"] || !IsToken(token) || AXU64(first, @"protocol") != 1 || !AXNum(first, @"identity") ||
        first.count != (surface ? 5 : 4))
      _exit(64);
    double initMs = AXNowMs() - started;
    // The shell's service is looked up before the sandbox closes Mach look-ups. A channel the
    // shell offered and this host cannot open is a start-up error, never a silent fallback.
    if (surface) {
      NSString* failed = AXSurfaceConnect(surface, getppid());
      if (failed) Fatal(failed, 70);
    }
    // Before AppKit and before any WebKit object: nothing of either runs unsandboxed.
    if (gArgs.sandbox) {
      if (gArgs.strict) {
        // The attempt may break inside AppKit or WebKit: leave quietly, with a status the
        // shell sees, and without a crash report on a machine somebody is working at.
        int quiet[] = {SIGABRT, SIGSEGV, SIGBUS, SIGILL, SIGTRAP, SIGSYS};
        for (size_t i = 0; i < sizeof quiet / sizeof quiet[0]; i++) signal(quiet[i], QuietExit);
      }
      NSString* failed = ApplySandbox(store, gArgs.grants, gArgs.strict, gArgs.loopbackPort);
      if (failed) Fatal(failed, 71);
    }
    double sandboxMs = AXNowMs() - started - initMs;

    [NSApplication sharedApplication];
    [NSApp setActivationPolicy:NSApplicationActivationPolicyAccessory];
    double appkitMs = AXNowMs() - started - initMs - sandboxMs;
    NSString* problem = PrivateSelfTest(gArgs.hideSymbol);
    if (problem) Fatal(problem, 70);
    problem = InstallWindowGate();
    if (problem) Fatal(problem, 70);
    if ([gRemoteElementClass respondsToSelector:@selector(setRemoteUIApp:)]) [(Class<AXRemoteElement>)gRemoteElementClass setRemoteUIApp:YES];

    AXHostPlacement* placement = [AXHostPlacement new];
    gWindowPlacement = placement;
    placement.offscreen = gArgs.offscreen;
    placement.layerMode = gArgs.layerMode;
    AXWKEngine* engine = [[AXWKEngine alloc] initWithPlacement:placement emit:^(NSString* event, NSDictionary* fields) { Emit(event, fields); }
                                                      identity:store];
    engine.congested = ^BOOL { return Congested(); };
    engine.downloadDir = gArgs.downloadDir;
    engine.freezeUnsupported = gFreezeUnsupported;
    engine.reportsLifecycle = YES;
    AXSurfaceStart(engine, ^(NSString* event, NSDictionary* fields) { Send(event, fields); }, ^(NSString* reason) { Fatal(reason, 64); });
    if (gFreezeUnsupported)
      fprintf(stderr, "axio-wk lifecycle: background only, no tab is ever frozen (%s)\n", gFreezeUnsupported.UTF8String);
    // The first command was `init`; it is answered with `hello` and not handled again.
    const char* bytes = inbox.bytes;
    const char* newline = memchr(bytes, '\n', inbox.length);
    [inbox replaceBytesInRange:NSMakeRange(0, (NSUInteger)(newline - bytes) + 1) withBytes:NULL length:0];
    BOOL hooks = NO;
#ifdef AXIO_TEST_HOOKS
    hooks = YES;
#endif
    Send(@"hello", @{@"token": token, @"pid": @(getpid()), @"protocol": @1, @"engine": @"webkit", @"build_id": @AXIO_BUILD_ID,
                     @"test_hooks": @(hooks), @"restore_full": @NO, @"presentation": @"remote_layer", @"sandboxed": @(gArgs.sandbox)});
    NSBundle* webkit = [NSBundle bundleForClass:WKWebView.class];
    fprintf(stderr, "axio-wk hello pid=%d webkit=%s start_ms=%.1f init_ms=%.1f sandbox_ms=%.1f appkit_ms=%.1f strict=%d sandboxed=%d\n", getpid(),
            [[webkit objectForInfoDictionaryKey:@"CFBundleVersion"] UTF8String] ?: "", AXNowMs() - started, initMs, sandboxMs, appkitMs,
            gArgs.strict, gArgs.sandbox);
    dispatch_source_t beat = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, dispatch_get_main_queue());
    dispatch_source_set_timer(beat, dispatch_time(DISPATCH_TIME_NOW, NSEC_PER_SEC), NSEC_PER_SEC, 50 * NSEC_PER_MSEC);
    __block uint64_t count = 0;
    // From the main thread on purpose: a wedged WebKit UI thread stops the heartbeat.
    dispatch_source_set_event_handler(beat, ^{
      Send(@"heartbeat", @{@"n": @(++count)});
      for (NSNumber* target in placement.slots.allKeys) [placement check:target.unsignedLongLongValue];
    });
    dispatch_resume(beat);

    dispatch_source_t reader = dispatch_source_create(DISPATCH_SOURCE_TYPE_READ, kChannelFd, 0, dispatch_get_main_queue());
    __block dispatch_block_t parse = nil;
    dispatch_source_set_event_handler(reader, ^{
      char buffer[16384];
      for (;;) {
        ssize_t n = read(kChannelFd, buffer, sizeof buffer);
        if (n == 0) { [engine closeAll]; _exit(0); }  // the shell closed the channel
        if (n < 0) { if (errno == EINTR) continue; if (errno == EAGAIN || errno == EWOULDBLOCK) break; _exit(0); }
        [inbox appendBytes:buffer length:(NSUInteger)n];
        if (n < (ssize_t)sizeof buffer) break;
      }
      parse();
    });
    parse = ^{
      for (;;) {
        const char* at = inbox.bytes;
        const char* end = inbox.length ? memchr(at, '\n', inbox.length) : NULL;
        if (!end) { if (inbox.length > kMaxLine) Fatal(@"line_too_long", 64); break; }
        NSUInteger length = (NSUInteger)(end - at);
        if (length > kMaxLine) Fatal(@"line_too_long", 64);
        NSData* line = [inbox subdataWithRange:NSMakeRange(0, length)];
        [inbox replaceBytesInRange:NSMakeRange(0, length + 1) withBytes:NULL length:0];
        NSDictionary* command = [NSJSONSerialization JSONObjectWithData:line options:0 error:nil];
        if (![command isKindOfClass:NSDictionary.class]) Fatal(@"malformed_command", 64);
        HandleControl(command, engine, placement);
      }
    };
    dispatch_resume(reader);
    dispatch_async(dispatch_get_main_queue(), ^{ parse(); });  // commands that came with `init`
    [NSApp run];
  }
  return 0;
}
