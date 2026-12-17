// AxioSozo Native, macOS WebKit host: the part that owns the WKWebViews.
//
// The same code runs in both placements this exploration compares:
//   A (helper):   inside `axio_wk_host`, a process of its own; the shell shows each
//                 target's layer tree through a CAContext / CALayerHost pair.
//   B (in shell): inside the shell, each WKWebView a child view of the shell's window.
// Everything the engine tells the shell goes out through one `emit` block as
// (name, fields); in placement A that is the socket, in B a direct call into the same
// validator. Exploration code (docs/native/findings/webkit-host-mac.md).
#import <Cocoa/Cocoa.h>
#import <WebKit/WebKit.h>

double AXNowMs(void);  // CLOCK_UPTIME_RAW in ms: one clock for shell, host and the test driver

typedef void (^AXEmit)(NSString* name, NSDictionary* fields);

// Where a target's view lives. The placement owns windows, layers and visibility.
@protocol AXPlacement <NSObject>
// `origin` is where the target's content rectangle is on screen (bottom left, global
// coordinates), when the shell said so: a placement with a window of its own puts it there,
// so that what WebKit opens next to its view (menus, pickers, tooltips) opens over the page.
- (NSString*)placeView:(WKWebView*)view target:(uint64_t)target size:(NSSize)size origin:(NSPoint)origin known:(BOOL)known;  // error or nil
- (void)moveTarget:(uint64_t)target view:(WKWebView*)view origin:(NSPoint)origin;
- (void)resizeTarget:(uint64_t)target view:(WKWebView*)view size:(NSSize)size;
- (void)setTarget:(uint64_t)target view:(WKWebView*)view visible:(BOOL)visible;
- (void)setTarget:(uint64_t)target view:(WKWebView*)view focused:(BOOL)focused;
// The host-side hold (review 2, I3): is the target's tree what the shell's window shows? NO
// from creation and from every commit until the shell's `commit_ack` for that document.
- (void)setTarget:(uint64_t)target view:(WKWebView*)view published:(BOOL)published;
// May a window open for this target (WebKit's menus, pickers, bubbles, tooltips)? Only while
// it is visible, not covered by the shell and not held. NO also closes the open ones.
- (void)setTarget:(uint64_t)target view:(WKWebView*)view windowsAllowed:(BOOL)allowed;
// The shell sent input (pointer, wheel, key, IME) to this target: for a second, a window that
// opens and has no parent window is this target's. Focus alone does not count (review 2,
// re-check 2 problem 1).
- (void)activeTarget:(uint64_t)target;
- (void)removeTarget:(uint64_t)target view:(WKWebView*)view;
@end

@interface AXWKEngine : NSObject
// `identity` is nil for an in-memory store, or a UUID string for a persistent store of
// that identity (WKWebsiteDataStore dataStoreForIdentifier:, public API).
// Is the writer to the shell behind? Then the engine sends nothing a page can make more of:
// the newest latest-state values wait here, requests are refused at the source. nil = never
// (placement B has no pipe).
@property (copy) BOOL (^congested)(void);
- (instancetype)initWithPlacement:(id<AXPlacement>)placement emit:(AXEmit)emit identity:(NSString*)identity;
// One command from the shell. Every command is answered with exactly one `completed`
// event, except the lossy ones (mouse move, wheel). Fields are type-checked here too:
// a wrong type is an error answer, never an exception.
- (void)handle:(NSDictionary*)command;
- (NSArray<NSString*>*)privateAPIUsed;     // selectors that were found and used
- (NSArray<NSString*>*)privateAPIMissing;  // selectors that were looked up and not found
- (WKWebView*)viewForTarget:(uint64_t)target;
- (NSDictionary*)pressure;                  // what was held back or refused while the writer was behind
- (void)closeAll;
// Remote-layer surface channel (contract §17a.1, wk_host.m). Input the shell aimed at
// document `gen` of `target`, as an engine command (`mouse`, `wheel`, `key`, `ime`): nil when
// it reached the page, else why not: `unknown_target`, `stale` (another document is current),
// `held` (the current one is not on screen yet), `covered` (the shell's cover is over it),
// or the engine's own error for the command. Never sent to another target or document.
- (NSString*)deliverInput:(NSDictionary*)command target:(uint64_t)target gen:(uint64_t)gen;
- (BOOL)hasTarget:(uint64_t)target;
- (NSSize)sizeOfTarget:(uint64_t)target;  // the view's logical size; zero when there is no such target
- (BOOL)targetVisible:(uint64_t)target;
// Runs `block` on the main queue once the target's next presentation update has reached the
// window server (WebKit's private `_doAfterNextPresentationUpdate:`), so that what the shell
// shows next is drawn at the size the view has now. A view that never presents (no window,
// gone, or the selector missing) still gets its answer, after 250 ms.
- (void)afterPresentation:(uint64_t)target run:(dispatch_block_t)block;
// Where an allowed download goes (axio-control/1 `answer`): the file keeps its suggested name,
// cleaned, in this folder. nil: every download is refused.
@property (copy) NSString* downloadDir;
// Why this host never freezes a target (contract §21.9: `freezable: false`), or nil when it
// may: set once at start, before the first target (a private name the freeze needs is missing).
@property (copy) NSString* freezeUnsupported;
// The shell speaks axio-control/1 and so takes `lifecycle` events (wk_host.m); NO for the
// exploration shell (placement B), which has no such event and never freezes.
@property BOOL reportsLifecycle;
@end

// Typed readers for untrusted dictionaries (both sides use them).
NSString* AXStr(NSDictionary* d, NSString* key);           // NSString or nil
NSNumber* AXNum(NSDictionary* d, NSString* key);           // finite NSNumber (never a BOOL) or nil
BOOL AXBoolField(NSDictionary* d, NSString* key, BOOL fallback);
double AXDbl(NSDictionary* d, NSString* key, double fallback);
uint64_t AXU64(NSDictionary* d, NSString* key);            // 0 when absent or not a non-negative integer
