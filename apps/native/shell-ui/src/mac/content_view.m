// The engine's content inside the GPUI window (macOS): one layer-hosting NSView that GPUI
// places as a NativeView, beneath its own Metal layer, so the omnibox dropdown painted
// after it covers it.
//
// view.layer (geometryFlipped, window colour)
//   viewport (autoresized, rounded, masksToBounds)
//   ├── content  IOSurface of the selected tab's frame (frames mode), no copy
//   ├── popup    IOSurface of its popup
//   ├── remoteClip (masksToBounds) the size the host confirmed (contract §17a.1 resize hold)
//   │   └── remote   CALayerHost of the engine host's published CAContext (remote-layer mode)
//   └── cover    CGImage of the shell's cover or panel, above everything
//
// The compositor (native-compositor) decides the scene; this file only shows it, like the
// compositor's own CALayer backend minus the chrome slot (GPUI draws the chrome). Every
// scene is one CATransaction, committed and flushed before axcv_commit returns (contract
// §17a: the cover is with the render server before commit_ack). Presentation comes from
// the view's display link: a transaction committed before the previous tick is on screen.
//
// Input (contract §17a.1): while the view is first responder (GPUI focused the page), keys,
// the input method's composition, pointer and wheel go to the page sink in Rust, which
// stamps each with the tab and document the window showed when it arrived; the engine
// routes them through the compositor, which drops any whose tab or document is no longer
// shown. GPUI's reserved actions (omnibox, F6, sidebar, tab switching) are taken before the
// view ever sees them. Key equivalents (Cmd/Ctrl) are left to GPUI's bindings.
//
// The input method runs here (NSTextInputClient): a composition goes to the page as
// IME_SET_COMPOSITION / IME_COMMIT / IME_FINISH, plain typing as keys. In a password field
// it does not run, and secure keyboard entry is on while the page's focused field is one
// (axcv_set_secure, from the compositor's `secure_input_shown`).
#import <AppKit/AppKit.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <Carbon/Carbon.h>
#import <QuartzCore/QuartzCore.h>
#import <IOSurface/IOSurface.h>
#import <objc/message.h>
#import <objc/runtime.h>

typedef struct {
    const uint32_t *pixels;  // BGRA, premultiplied, row-major
    uint32_t width, height;  // physical px
} AxcvImage;

typedef struct {
    uint64_t txn;
    uint32_t cw, ch;  // content size, logical px
    double scale;
    IOSurfaceRef content;
    uint32_t content_w, content_h;  // physical px painted
    IOSurfaceRef popup;
    int32_t popup_x, popup_y;
    uint32_t popup_w, popup_h;
    uint32_t remote;  // context id, 0: none
    uint32_t remote_w, remote_h;  // logical: how much of it shows (never more than its host confirmed); 0: all
    AxcvImage cover;  // pixels NULL: uncovered
} AxcvScene;

// One page-bound event. kind: 1 key down, 2 key up, 3 pointer down, 4 pointer up, 5 pointer
// move, 6 wheel, 7 composition (text, sel_start..sel_end), 8 commit (text), 9 composition
// finished as typed, 10 composition cancelled. Not for the page: 11 focus or activation
// changed (wakes the loop), 12 a key press went to the input method (new input), 13 the view
// ended the composition (its late steps are dropped). Positions: view (content) logical px,
// top left.
typedef struct {
    uint32_t kind;
    uint32_t code;       // macOS virtual key code
    uint32_t modifiers;  // the wire's mask: 1 shift, 2 control, 4 alt, 8 meta
    uint32_t button;     // 1 left, 2 middle, 3 right
    uint32_t clicks;
    uint32_t sel_start, sel_end;
    uint32_t repeat;
    double x, y;
    double dx, dy;  // wheel, logical px, W3C direction (positive: towards the end of the page)
    uint32_t precise;
    uint32_t phase, momentum;  // wheel: the wire's Phase (0 none, 1 may begin, 2 began, 3 changed,
                               // 4 stationary, 5 ended, 6 cancelled) of the gesture and its momentum
    const char *text;
} AxcvEvent;
typedef void (*AxcvSink)(void *ctx, const AxcvEvent *event);

@interface AxcvPane : NSObject
@property(strong) CALayer *clip, *content, *popup, *remoteClip, *remote, *cover;
@end

// The divider is painted by a CALayer, which AppKit does not expose as a control.
@interface AxcvSplitButton : NSAccessibilityElement <NSAccessibilityButton>
@property(weak) NSView *owner;
@end

@interface AxcvView : NSView <NSTextInputClient>
@property(strong) CALayer *viewport;
@property(strong) AxcvPane *primary, *secondary;
@property uint32_t focusedPane;
@property(strong) CALayer *grip, *dropHint;
@property(strong) AxcvSplitButton *splitButton;
@property BOOL stacked, gripPressed, gripDragged;
@property NSPoint gripStart;
@property NSInteger gripTip;
@property(strong) CADisplayLink *link;
@property uint64_t committed;
@property uint64_t shown;
@property uint64_t committedAtLastTick;
@property uint64_t ticks;
@property AxcvSink sink;
@property void *sinkCtx;
@property(copy) NSString *axLabel;
// The page's focused field (from the compositor): 0 none, 2 password, else text.
@property uint32_t textMode;
@property NSRect caret;  // view coordinates
@property BOOL composing;
@property BOOL secure;   // EnableSecureEventInput is on for this view
@property BOOL palette;  // this view opened the character picker; it has not closed yet
@property(copy) NSString *marked;
@property BOOL inKeyDown, imeTook;
@property(strong) NSMutableIndexSet *imeKeys;  // key codes whose down the input method took
// Key codes whose press was handed to the input method on the route shown now: only their
// repeats go to it (a repeat is never new input, §17a.1 item 3).
@property(strong) NSMutableIndexSet *imePressed;
@property(strong) NSTrackingArea *tracking;
- (BOOL)endComposition;
- (void)sendGripAction:(uint32_t)side;
@end

@implementation AxcvSplitButton
- (id)accessibilityParent { return self.owner; }
- (NSString *)accessibilityLabel { return @"Split view options"; }
- (NSRect)accessibilityFrame {
    AxcvView *view = self.accessibilityParent;
    if (!view.window || view.splitButton != self) return NSZeroRect;
    return [view.window convertRectToScreen:[view convertRect:self.accessibilityFrameInParentSpace toView:nil]];
}
- (BOOL)accessibilityPerformPress {
    AxcvView *view = self.accessibilityParent;
    if (view.splitButton != self || !view.secondary || !view.sink || view.gripPressed) return NO;
    [view sendGripAction:0];
    return YES;
}
@end

static Class host_class(void) { return NSClassFromString(@"CALayerHost"); }

static CALayer *plain_layer(void) {
    CALayer *layer = [CALayer layer];
    layer.anchorPoint = CGPointZero;
    layer.contentsGravity = kCAGravityResize;
    layer.hidden = YES;
    layer.magnificationFilter = kCAFilterNearest;  // a frame is shown at its own size (§8)
    layer.minificationFilter = kCAFilterNearest;
    return layer;
}

// Whether a key press opens the character picker for the page's field: Ctrl-Cmd-Space alone
// (kVK_Space, no Shift or Option), with a focused text field that is not a password field.
// Whether the page has the keyboard: the view is its window's first responder, in the key
// window. Or the view opened the character picker and the app is still active: the picker
// is a panel of this app that takes key status from the window while it is open, and its
// pick comes back to this view (insertText:) before the window is key again; keys typed
// meanwhile go to the picker's own search field, never to the page (on-screen run, 13 Dec).
int axcv_page_has_keyboard(int first_responder, int key_window, int palette, int app_active) {
    return first_responder && (key_window || (palette && app_active));
}
int axcv_opens_character_palette(uint16_t key_code, uint64_t flags, uint32_t text_mode) {
    uint64_t mods = flags & (NSEventModifierFlagShift | NSEventModifierFlagControl | NSEventModifierFlagOption | NSEventModifierFlagCommand);
    return key_code == 49 && mods == (NSEventModifierFlagControl | NSEventModifierFlagCommand) && text_mode != 0 && text_mode != 2;
}

@implementation AxcvPane
- (instancetype)init {
    self = [super init];
    if (!self) return nil;
    self.clip = [CALayer layer];
    self.clip.masksToBounds = YES;
    self.content = plain_layer();
    self.popup = plain_layer();
    Class cls = host_class();
    self.remote = cls ? [cls new] : nil;
    if (self.remote) {
        self.remote.anchorPoint = CGPointZero;
        self.remote.hidden = YES;
    }
    self.remoteClip = [CALayer layer];
    self.remoteClip.anchorPoint = CGPointZero;
    self.remoteClip.masksToBounds = YES;
    self.cover = plain_layer();
    CGColorRef grey = CGColorCreateSRGB(0x30 / 255.0, 0x30 / 255.0, 0x30 / 255.0, 1);
    self.cover.backgroundColor = grey;  // the compositor's COVER colour, also without contents
    CGColorRelease(grey);
    self.cover.hidden = NO;  // covered until the first scene says otherwise
    [self.clip addSublayer:self.content];
    [self.clip addSublayer:self.popup];
    [self.clip addSublayer:self.remoteClip];
    if (self.remote) [self.remoteClip addSublayer:self.remote];
    [self.clip addSublayer:self.cover];
    return self;
}
@end

@implementation AxcvView
- (instancetype)initWithFrame:(NSRect)frame {
    self = [super initWithFrame:frame];
    CALayer *root = [CALayer layer];
    root.geometryFlipped = YES;
    root.masksToBounds = YES;
    root.backgroundColor = CGColorGetConstantColor(kCGColorClear);
    self.layer = root;  // layer-hosting: we own the tree
    self.wantsLayer = YES;
    // AppKit/GPUI own the outer view geometry. Keep every web layer, including
    // popups, transition covers and the remote layer, inside one clip we own.
    self.viewport = [CALayer layer];
    self.viewport.frame = root.bounds;
    self.viewport.autoresizingMask = kCALayerWidthSizable | kCALayerHeightSizable;
    self.viewport.masksToBounds = YES;
    self.viewport.cornerCurve = kCACornerCurveCircular;
    [root addSublayer:self.viewport];
    self.imeKeys = [NSMutableIndexSet indexSet];
    self.imePressed = [NSMutableIndexSet indexSet];
    self.primary = [AxcvPane new];
    self.primary.clip.frame = self.viewport.bounds;
    [self.viewport addSublayer:self.primary.clip];
    self.axLabel = @"Page";
    // The app's activation decides secure entry: the refresh loop looks at once (11 wakes it).
    NSNotificationCenter *center = NSNotificationCenter.defaultCenter;
    [center addObserver:self selector:@selector(stateChanged:) name:NSApplicationDidBecomeActiveNotification object:nil];
    [center addObserver:self selector:@selector(appResigned:) name:NSApplicationDidResignActiveNotification object:nil];
    [center addObserver:self selector:@selector(stateChanged:) name:NSWindowDidBecomeKeyNotification object:nil];
    [center addObserver:self selector:@selector(stateChanged:) name:NSWindowDidResignKeyNotification object:nil];
    return self;
}
- (void)dealloc { [NSNotificationCenter.defaultCenter removeObserver:self]; }
// Focus or activation changed: no event for the page, only a wake of the refresh loop,
// which reads the state (axcv_state) and follows it (page focus, secure entry).
- (void)stateChanged:(NSNotification *)note {
    // The window is key again (the picker closed, or the user went elsewhere in it): the
    // picker no longer speaks for the page.
    if ([note.name isEqualToString:NSWindowDidBecomeKeyNotification] && note.object == self.window) self.palette = NO;
    AxcvEvent ev = {.kind = 11};
    [self emit:&ev text:nil];
}
// The app was left: secure keyboard entry goes off here, at once, not after the refresh loop
// has run (it may not run promptly in an inactive app; the on-screen run of 12 Dec saw it still
// on 150 ms later). The loop turns it back on when the app is active again and the shown
// page's focused field is still a password field (axcv_set_secure).
- (void)appResigned:(NSNotification *)note {
    self.palette = NO;
    if (self.secure) DisableSecureEventInput();
    self.secure = NO;
    [self stateChanged:note];
}
- (BOOL)becomeFirstResponder {
    BOOL ok = [super becomeFirstResponder];
    [self stateChanged:nil];
    return ok;
}
- (BOOL)resignFirstResponder {
    BOOL ok = [super resignFirstResponder];
    if (ok) self.palette = NO;
    // The UI takes the keyboard (Cmd-L): a composition on the page ends here, as the
    // compositor ends it on the page (IME_FINISH), and is never continued when the page has
    // the keyboard again (§17a.1 item 3).
    if (ok) {
        [self endComposition];
        [self.imePressed removeAllIndexes];
    }
    [self stateChanged:nil];
    return ok;
}
// Ends the composition: the sink is told first (kind 13), so whatever the input method sends
// for it from now on, also from within discardMarkedText, is dropped; then the marked text
// goes and the input method is told to forget it. YES: there was marked text.
- (BOOL)endComposition {
    [self.imePressed removeAllIndexes];
    if (!self.marked.length) return NO;
    AxcvEvent ev = {.kind = 13};
    [self emit:&ev text:nil];
    self.marked = nil;
    [self.inputContext discardMarkedText];
    return YES;
}
- (BOOL)isFlipped { return YES; }
- (BOOL)acceptsFirstResponder { return YES; }
- (BOOL)wantsUpdateLayer { return YES; }
- (void)viewDidMoveToWindow {
    [super viewDidMoveToWindow];
    [self.link invalidate];
    self.link = nil;
    if (self.window) {
        self.link = [self displayLinkWithTarget:self selector:@selector(tick:)];
        [self.link addToRunLoop:[NSRunLoop mainRunLoop] forMode:NSRunLoopCommonModes];
    }
}
// Once per refresh of the window's display: what was committed before the previous tick
// is on screen now.
- (void)tick:(CADisplayLink *)link {
    self.ticks += 1;
    if (self.committedAtLastTick > self.shown) self.shown = self.committedAtLastTick;
    self.committedAtLastTick = self.committed;
    // Nothing pending: stop waking every refresh (idle CPU). A commit starts it again.
    if (self.shown >= self.committed) link.paused = YES;
}
static uint32_t mods(NSEventModifierFlags f) {
    // The wire's modifier mask (native-compositor input.rs): shift, control, alt, meta.
    return ((f & NSEventModifierFlagShift) ? 1 : 0) | ((f & NSEventModifierFlagControl) ? 2 : 0) |
           ((f & NSEventModifierFlagOption) ? 4 : 0) | ((f & NSEventModifierFlagCommand) ? 8 : 0);
}
- (void)emit:(AxcvEvent *)event text:(NSString *)text {
    if (!self.sink) return;
    event->text = text.UTF8String ?: "";
    self.sink(self.sinkCtx, event);
}
- (void)key:(uint32_t)kind event:(NSEvent *)e {
    AxcvEvent ev = {.kind = kind, .code = e.keyCode, .modifiers = mods(e.modifierFlags), .repeat = e.isARepeat ? 1 : 0};
    [self emit:&ev text:e.characters ?: @""];
}
- (void)pointer:(uint32_t)kind button:(uint32_t)button event:(NSEvent *)e {
    NSPoint p = [self convertPoint:e.locationInWindow fromView:nil];
    AxcvEvent ev = {.kind = kind, .modifiers = mods(e.modifierFlags), .button = button, .x = p.x, .y = p.y,
                    .clicks = (kind == 3 || kind == 4) ? (uint32_t)MIN(MAX(e.clickCount, 0), 3) : 0};
    [self emit:&ev text:nil];
}
- (void)keyDown:(NSEvent *)e {
    // The input method runs in an editable field that is not a password field (§11): what it
    // composes goes to the page as a composition; a key it does not take goes as a key.
    if (self.textMode != 0 && self.textMode != 2 && self.inputContext) {
        // A repeat of a key whose press the input method did not get on the route shown now
        // (pressed before a switch, a commit or the UI taking the keyboard) is not handed to
        // it: it would answer with marked text, a composition the user never began here. It
        // goes as a key repeat, which the compositor drops (`unmatched_repeat`).
        if (e.isARepeat && ![self.imePressed containsIndex:e.keyCode]) {
            [self key:1 event:e];
            return;
        }
        if (!e.isARepeat) {
            [self.imePressed addIndex:e.keyCode];
            AxcvEvent pressed = {.kind = 12};
            [self emit:&pressed text:nil];
        }
        self.imeTook = NO;
        self.inKeyDown = YES;
        [self.inputContext handleEvent:e];
        self.inKeyDown = NO;
        if (self.imeTook) {
            [self.imeKeys addIndex:e.keyCode];
            return;
        }
    }
    [self key:1 event:e];
}
- (void)keyUp:(NSEvent *)e {
    [self.imePressed removeIndex:e.keyCode];
    if ([self.imeKeys containsIndex:e.keyCode]) {
        [self.imeKeys removeIndex:e.keyCode];
        return;
    }
    [self key:2 event:e];
}
// This grip belongs to the window, outside both page input streams.
- (void)layoutGrip {
    if (self.gripTip) { [self removeToolTip:self.gripTip]; self.gripTip = 0; }
    if (!self.secondary) {
        self.splitButton.owner = nil;
        self.splitButton = nil;
        [self.grip removeFromSuperlayer];
        self.grip = nil;
        [self.dropHint removeFromSuperlayer];
        self.dropHint = nil;
        self.gripPressed = self.gripDragged = NO;
        return;
    }
    if (!self.grip) {
        // One round control on the divider, with the system's split symbol: the same press
        // and drag as before, drawn as a native glyph instead of a row of dots.
        self.grip = [CALayer layer];
        self.splitButton = [AxcvSplitButton new];
        self.splitButton.owner = self;
        self.splitButton.accessibilityRole = NSAccessibilityButtonRole;
        self.splitButton.accessibilityEnabled = YES;
        self.grip.backgroundColor = [NSColor colorWithWhite:.14 alpha:.96].CGColor;
        self.grip.borderWidth = 1;
        self.grip.borderColor = [NSColor colorWithWhite:1 alpha:.16].CGColor;
        self.grip.cornerRadius = 13;
        CALayer *glyph = [CALayer layer];
        glyph.contentsGravity = kCAGravityCenter;
        [self.grip addSublayer:glyph];
        self.dropHint = [CALayer layer];
        self.dropHint.cornerRadius = 9;
        self.dropHint.hidden = YES;
        self.dropHint.borderWidth = 2;
        self.dropHint.borderColor = NSColor.controlAccentColor.CGColor;
        self.dropHint.backgroundColor = [NSColor.controlAccentColor colorWithAlphaComponent:.15].CGColor;
        [self.viewport addSublayer:self.dropHint];
        [self.viewport addSublayer:self.grip];
    }
    CGRect a = self.primary.clip.frame, b = self.secondary.clip.frame;
    CGFloat center = self.stacked ? (CGRectGetMaxY(a) + b.origin.y)/2 : (CGRectGetMaxX(a) + b.origin.x)/2;
    self.grip.frame = self.stacked ? CGRectMake(14, center-13, 26, 26) : CGRectMake(center-13, 14, 26, 26);
    self.splitButton.accessibilityFrameInParentSpace = CGRectInset(self.grip.frame, -2, -2);
    CALayer *glyph = self.grip.sublayers.firstObject;
    glyph.frame = self.grip.bounds;
    CGFloat scale = self.window.backingScaleFactor ?: 2;
    NSImage *symbol = [NSImage imageWithSystemSymbolName:self.stacked ? @"rectangle.split.1x2" : @"rectangle.split.2x1"
                                accessibilityDescription:@"Split view options"];
    NSImageSymbolConfiguration *look = [[NSImageSymbolConfiguration configurationWithPointSize:13 weight:NSFontWeightMedium]
        configurationByApplyingConfiguration:[NSImageSymbolConfiguration configurationWithPaletteColors:@[[NSColor colorWithWhite:1 alpha:.92]]]];
    symbol = [symbol imageWithSymbolConfiguration:look];
    glyph.contentsScale = scale;
    glyph.contents = symbol ? [symbol layerContentsForContentsScale:scale] : nil;
    self.gripTip = [self addToolTipRect:CGRectInset(self.grip.frame, -2, -2)
        owner:@"Split view options · Drag to move the active pane" userData:NULL];
}
- (void)mouseDown:(NSEvent *)e {
    NSPoint p = [self convertPoint:e.locationInWindow fromView:nil];
    if (self.secondary && CGRectContainsPoint(CGRectInset(self.grip.frame,-2,-2), p)) {
        self.gripStart = p;
        self.gripPressed = YES;
        self.gripDragged = NO;
        return;
    }
    [self pointer:3 button:1 event:e];
}
// Drop zones correspond to the closest edge, with a neutral centre for cancellation.
- (uint32_t)dropSide:(NSPoint)p {
    if (!NSPointInRect(p, self.bounds)) return 0;
    CGFloat x = p.x / MAX(1, self.bounds.size.width) - .5;
    CGFloat y = p.y / MAX(1, self.bounds.size.height) - .5;
    if (MAX(fabs(x),fabs(y)) < .11) return 0;
    return fabs(x) > fabs(y) ? (x < 0 ? 1 : 2) : (y < 0 ? 3 : 4);
}
- (void)mouseUp:(NSEvent *)e {
    if (!self.gripPressed) { [self pointer:4 button:1 event:e]; return; }
    self.gripPressed = NO;
    self.dropHint.hidden = YES;
    uint32_t side = self.gripDragged ? [self dropSide:[self convertPoint:e.locationInWindow fromView:nil]] : 0;
    if (self.gripDragged && !side) return;
    [self sendGripAction:side];
}
- (void)sendGripAction:(uint32_t)side {
    AxcvEvent action = {.kind=15, .code=side, .x=CGRectGetMaxX(self.grip.frame)+4, .y=CGRectGetMinY(self.grip.frame)};
    [self emit:&action text:nil];
}
- (void)rightMouseDown:(NSEvent *)e { [self pointer:3 button:3 event:e]; }
- (void)rightMouseUp:(NSEvent *)e { [self pointer:4 button:3 event:e]; }
- (void)mouseDragged:(NSEvent *)e {
    if (!self.gripPressed) { [self pointer:5 button:1 event:e]; return; }
    NSPoint p = [self convertPoint:e.locationInWindow fromView:nil];
    if (!self.gripDragged && hypot(p.x-self.gripStart.x,p.y-self.gripStart.y) < 5) return;
    self.gripDragged = YES;
    uint32_t side = [self dropSide:p];
    [CATransaction begin];
    [CATransaction setDisableActions:YES];
    self.dropHint.hidden = side == 0;
    if (side) {
        NSRect rect = self.bounds;
        CGFloat ratio = self.stacked ? CGRectGetHeight(self.primary.clip.frame)/MAX(1, self.bounds.size.height)
                                     : CGRectGetWidth(self.primary.clip.frame)/MAX(1, self.bounds.size.width);
        if (side < 3) {
            if (side == 2) rect.origin.x = rect.size.width*ratio;
            rect.size.width *= side == 2 ? 1-ratio : ratio;
        } else {
            if (side == 4) rect.origin.y = rect.size.height*ratio;
            rect.size.height *= side == 4 ? 1-ratio : ratio;
        }
        self.dropHint.frame = CGRectInset(rect, 5, 5);
    }
    [CATransaction commit];
}
- (void)rightMouseDragged:(NSEvent *)e { [self pointer:5 button:3 event:e]; }
- (void)mouseMoved:(NSEvent *)e { [self pointer:5 button:0 event:e]; }
// AppKit's NSEventPhase as the wire's Phase.
static uint32_t phase(NSEventPhase p) {
    if (p & NSEventPhaseCancelled) return 6;
    if (p & NSEventPhaseEnded) return 5;
    if (p & NSEventPhaseStationary) return 4;
    if (p & NSEventPhaseChanged) return 3;
    if (p & NSEventPhaseBegan) return 2;
    if (p & NSEventPhaseMayBegin) return 1;
    return 0;
}
- (void)pageMagnification:(double)delta phase:(NSEventPhase)p {
    AxcvEvent ev = {.kind = 14, .dx = delta, .phase = phase(p)};
    [self emit:&ev text:nil];
}
- (void)magnifyWithEvent:(NSEvent *)event {
    NSPoint pos = [self convertPoint:event.locationInWindow fromView:nil];
    AxcvEvent ev = {.kind = 14, .dx = event.magnification, .phase = phase(event.phase), .x = pos.x, .y = pos.y};
    [self emit:&ev text:nil];
}
- (void)scrollWheel:(NSEvent *)e {
    [self scrollWheel:e atPoint:[self convertPoint:e.locationInWindow fromView:nil]];
}
- (void)scrollWheel:(NSEvent *)e atPoint:(NSPoint)p {
    double unit = e.hasPreciseScrollingDeltas ? 1 : 40;  // a line of a mouse wheel
    // AppKit's deltas point where the content moves; the W3C's where the view goes. The
    // phases make a trackpad scroll and its momentum one input (§17a.1 item 3): the
    // compositor ends it on the page it began on and drops the rest after a switch.
    AxcvEvent ev = {.kind = 6, .modifiers = mods(e.modifierFlags), .x = p.x, .y = p.y,
                    .dx = -e.scrollingDeltaX * unit, .dy = -e.scrollingDeltaY * unit, .precise = e.hasPreciseScrollingDeltas ? 1 : 0,
                    .phase = phase(e.phase), .momentum = phase(e.momentumPhase)};
    [self emit:&ev text:nil];
}
- (void)resetCursorRects {
    [super resetCursorRects];
    if (!self.secondary) return;
    CGRect a = self.primary.clip.frame, b = self.secondary.clip.frame;
    if (self.stacked) {
        [self addCursorRect:NSMakeRect(0, CGRectGetMaxY(a)-2, self.bounds.size.width, b.origin.y-CGRectGetMaxY(a)+4)
            cursor:NSCursor.resizeUpDownCursor];
    } else {
        [self addCursorRect:NSMakeRect(CGRectGetMaxX(a)-2, 0, b.origin.x-CGRectGetMaxX(a)+4, self.bounds.size.height)
            cursor:NSCursor.resizeLeftRightCursor];
    }
    [self addCursorRect:self.grip.frame cursor:NSCursor.openHandCursor];
}
- (void)updateTrackingAreas {
    [super updateTrackingAreas];
    if (self.tracking) [self removeTrackingArea:self.tracking];
    self.tracking = [[NSTrackingArea alloc] initWithRect:NSZeroRect
                                                 options:NSTrackingMouseMoved | NSTrackingActiveInKeyWindow | NSTrackingInVisibleRect
                                                   owner:self
                                                userInfo:nil];
    [self addTrackingArea:self.tracking];
}
// Ctrl-Cmd-Space, macOS's "Emoji & Symbols" key, in a field on the page: this view is that
// field's text input client, so it opens the picker, and the pick comes back through
// insertText: as a commit with no composition (kind 8), as dictation's does. GPUI does the
// same for its own fields (ShowCharacterPalette); before this, the page got the key as a key
// and no picker opened (hands-on test, 12 Dec). Not in a password field (macOS offers no
// picker there) and not without a field: then the key stays the page's, as before. Its
// key-up still goes to the page, which drops it (`unmatched_release`).
- (BOOL)performKeyEquivalent:(NSEvent *)e {
    // After reserved UI shortcuts, keep the native key code and function-key
    // character for editing. A generic GPUI key equivalent loses both.
    NSEventModifierFlags mods = e.modifierFlags & (NSEventModifierFlagCommand |
        NSEventModifierFlagOption | NSEventModifierFlagControl);
    if (self.textMode && mods == NSEventModifierFlagCommand && (e.keyCode == 123 || e.keyCode == 124)) {
        [self keyDown:e];
        return YES;
    }
    if (!axcv_opens_character_palette(e.keyCode, e.modifierFlags, self.textMode)) return NO;
    self.palette = YES;
    [NSApp orderFrontCharacterPalette:self];
    return YES;
}

// ---- NSTextInputClient: the platform input method, for the page ----
static NSString *plain(id string) {
    return [string isKindOfClass:NSAttributedString.class] ? [(NSAttributedString *)string string] : (NSString *)string ?: @"";
}
// NSString and the IME wire format count UTF-16 units. A split pair makes
// UTF8String nil, which would erase the entire event at the Rust boundary.
static NSUInteger ime_boundary(NSString *text, NSUInteger offset) {
    NSUInteger n = MIN(offset, text.length);
    if (n && n < text.length && CFStringIsSurrogateHighCharacter([text characterAtIndex:n - 1])
        && CFStringIsSurrogateLowCharacter([text characterAtIndex:n])) --n;
    return n;
}
static NSString *ime_text(NSString *text) {
    // Keep in sync with native_surface::wire::MAX_IME_TEXT.
    return text.length > 1024 ? [text substringToIndex:ime_boundary(text, 1024)] : text;
}
- (BOOL)hasMarkedText { return self.marked.length > 0; }
- (NSRange)markedRange { return self.marked.length ? NSMakeRange(0, self.marked.length) : NSMakeRange(NSNotFound, 0); }
- (NSRange)selectedRange { return NSMakeRange(self.marked.length, 0); }
- (void)setMarkedText:(id)string selectedRange:(NSRange)selected replacementRange:(NSRange)replacement {
    NSString *text = ime_text(plain(string));
    self.imeTook = YES;
    BOOL had = self.marked.length > 0;
    self.marked = text;
    if (!text.length && !had) return;
    NSUInteger start = MIN(selected.location, text.length);
    NSUInteger end = start + MIN(selected.length, text.length - start);
    AxcvEvent ev = {.kind = text.length ? 7 : 10, .sel_start = (uint32_t)ime_boundary(text, start),
                    .sel_end = (uint32_t)ime_boundary(text, end)};
    [self emit:&ev text:text];
}
- (void)unmarkText {
    if (!self.marked.length) return;
    self.marked = nil;
    AxcvEvent ev = {.kind = 9};
    [self emit:&ev text:nil];
}
- (void)insertText:(id)string replacementRange:(NSRange)replacement {
    NSString *text = plain(string);
    // Plain typing (no composition, during the key's own keyDown): the key carries it.
    if (self.inKeyDown && !self.marked.length) return;
    self.imeTook = YES;
    self.marked = nil;
    if (!text.length) return;
    AxcvEvent ev = {.kind = 8};
    [self emit:&ev text:ime_text(text)];
}
- (NSArray<NSAttributedStringKey> *)validAttributesForMarkedText { return @[]; }
- (NSAttributedString *)attributedSubstringForProposedRange:(NSRange)range actualRange:(NSRangePointer)actual { return nil; }
- (NSUInteger)characterIndexForPoint:(NSPoint)point { return NSNotFound; }
- (NSRect)firstRectForCharacterRange:(NSRange)range actualRange:(NSRangePointer)actual {
    // The caret the page reported (TEXT_INPUT), so the candidate window opens next to it.
    if (!self.window) return NSZeroRect;
    return [self.window convertRectToScreen:[self convertRect:self.caret toView:nil]];
}
- (void)doCommandBySelector:(SEL)selector {
    // Not the input method's: the key goes to the page as a key (keyDown sees imeTook NO).
}
// One element for the page until the engine's own tree is bridged (contract §17a.1
// ax_token / ax_parent are proposed, not in axio-control/1 yet).
- (BOOL)isAccessibilityElement { return YES; }
- (NSAccessibilityRole)accessibilityRole { return NSAccessibilityGroupRole; }
- (NSString *)accessibilityLabel { return self.axLabel; }
- (NSArray *)accessibilityChildren {
    NSArray *children = [super accessibilityChildren] ?: @[];
    return self.splitButton ? [children arrayByAddingObject:self.splitButton] : children;
}
- (id)accessibilityHitTest:(NSPoint)point {
    if (self.splitButton && NSPointInRect(point, self.splitButton.accessibilityFrame)) return self.splitButton;
    return [super accessibilityHitTest:point];
}
@end

// VoiceOver's focus in the GPUI chrome (on-screen run of 12 Dec: the focused element was the
// window while the address menu, its refusal or a highlighted row had the focus). GPUI hands
// the window's content view to AccessKit but makes its own GPUIView, a subview, first
// responder, and AppKit asks the first responder for the focused element: GPUIView is not an
// accessibility element, so AppKit answered with the window. GPUIView now forwards the
// question to the content view, where AccessKit answers with the chrome's focused node (or
// nothing while the GPUI view is not focused, and then GPUIView answers as before).
static IMP gGpuiFocusedUIElement;
static BOOL gInFocusForward;
static id AxcvGpuiFocusedUIElement(NSView *self, SEL cmd) {
    if (!gInFocusForward && self.superview) {
        gInFocusForward = YES;
        id focused = [self.superview accessibilityFocusedUIElement];
        gInFocusForward = NO;
        if (focused && focused != self.superview && focused != self.window) return focused;
    }
    return ((id (*)(id, SEL))gGpuiFocusedUIElement)(self, cmd);
}
static void AxcvForwardGpuiFocus(void) {
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        Class gpui = NSClassFromString(@"GPUIView");
        SEL sel = @selector(accessibilityFocusedUIElement);
        Method inherited = gpui ? class_getInstanceMethod(gpui, sel) : NULL;
        if (!inherited) return;
        gGpuiFocusedUIElement = method_getImplementation(inherited);
        if (!class_addMethod(gpui, sel, (IMP)AxcvGpuiFocusedUIElement, method_getTypeEncoding(inherited))) {
            // GPUIView defines it itself: wrap that one.
            gGpuiFocusedUIElement = method_setImplementation(class_getInstanceMethod(gpui, sel), (IMP)AxcvGpuiFocusedUIElement);
        }
    });
}

void *axcv_create(void) {
    AxcvForwardGpuiFocus();
    @autoreleasepool {
        AxcvView *view = [[AxcvView alloc] initWithFrame:NSMakeRect(0, 0, 100, 100)];
        return (__bridge_retained void *)view;
    }
}

void axcv_release(void *handle) {
    @autoreleasepool {
        AxcvView *view = (__bridge_transfer AxcvView *)handle;
        [view.link invalidate];
        view.link = nil;
        view.sink = NULL;
        if (view.secure) DisableSecureEventInput();
        view.secure = NO;
        view.primary.content.contents = nil;
        view.primary.popup.contents = nil;
        view.secondary.content.contents = nil;
        view.secondary.popup.contents = nil;
    }
}

void axcv_set_sink(void *handle, AxcvSink sink, void *ctx) {
    AxcvView *view = (__bridge AxcvView *)handle;
    view.sinkCtx = ctx;
    view.sink = sink;
}

// The colour under the page where it has not caught up with its size, and the corner
// radius of the page's card (0: edge to edge). Circular corners, the curve GPUI draws.
void axcv_focus_pane(void *handle, uint32_t side) {
    AxcvView *v = (__bridge AxcvView *)handle;
    if (v.focusedPane == side) return;
    v.focusedPane = side;
    [CATransaction begin];
    [CATransaction setDisableActions:YES];
    NSColor *color = [NSColor.controlAccentColor colorWithAlphaComponent:.58];
    v.primary.clip.borderColor = color.CGColor;
    v.secondary.clip.borderColor = color.CGColor;
    v.primary.clip.borderWidth = side == 1 ? 1 : 0;
    v.secondary.clip.borderWidth = side == 2 ? 1 : 0;
    [CATransaction commit];
}

void axcv_set_style(void *handle, uint32_t rgb, uint32_t edge, double radius, int covered) {
    @autoreleasepool {
        AxcvView *view = (__bridge AxcvView *)handle;
        CGColorRef color = CGColorCreateSRGB(((rgb >> 16) & 0xff) / 255.0, ((rgb >> 8) & 0xff) / 255.0, (rgb & 0xff) / 255.0, 1);
        [CATransaction begin];
        [CATransaction setDisableActions:YES];
        view.layer.backgroundColor = color;
        view.viewport.backgroundColor = color;
        view.viewport.cornerRadius = radius;
        // The stroke and page share a single continuous circular clip.
        CGColorRef line = CGColorCreateSRGB(((edge >> 16) & 255) / 255., ((edge >> 8) & 255) / 255., (edge & 255) / 255., 1);
        view.viewport.borderColor = line;
        view.viewport.borderWidth = view.secondary ? 0 : MIN(1., radius / 10.);
        CGColorRelease(line);
        // Two antialiased rounded edges can leak the engine's white blank
        // document. Leave only the window colour beneath the native start UI.
        view.viewport.hidden = covered != 0;
        view.primary.cover.backgroundColor = color;
        view.secondary.cover.backgroundColor = color;
        [CATransaction commit];
        CGColorRelease(color);
    }
}

// Read actual AppKit geometry, independent of the requested GPUI layout.
double axcv_clip_radius(void *handle) {
    AxcvView *v = (__bridge AxcvView *)handle;
    if (!v.window || !v.viewport.masksToBounds || !CGRectEqualToRect(v.layer.bounds, v.viewport.frame)
        || v.primary.clip.superlayer != v.viewport || !v.primary.clip.masksToBounds
        || v.primary.content.superlayer != v.primary.clip || v.primary.remoteClip.superlayer != v.primary.clip) return -1;
    return v.viewport.cornerRadius;
}

// Explicit fixture run only. Capture only this application's own test window.
// No desktop or foreign window, no permissions prompt, no event injection.
void axcv_lab_shot(void *handle, const char *path) {
    if (@available(macOS 14.4, *)) {
        NSWindow *window = ((__bridge AxcvView *)handle).window ?: NSApp.mainWindow;
        if (!window) { NSLog(@"Lab capture: no window"); return; }
        CGWindowID number = (CGWindowID)window.windowNumber;
        NSString *file = [NSString stringWithUTF8String:path];
        [SCShareableContent getCurrentProcessShareableContentWithCompletionHandler:^(SCShareableContent *content, NSError *error) {
            for (SCWindow *item in content.windows) {
                if (item.windowID != number || item.owningApplication.processID != NSProcessInfo.processInfo.processIdentifier) continue;
                SCContentFilter *filter = [[SCContentFilter alloc] initWithDesktopIndependentWindow:item];
                SCStreamConfiguration *config = [SCStreamConfiguration new];
                config.showsCursor = NO;
                config.ignoreShadowsSingleWindow = YES;
                // Keep one output pixel per backing pixel on Retina screens.
                CGFloat scale = filter.pointPixelScale;
                config.width = (size_t)llround(item.frame.size.width * scale);
                config.height = (size_t)llround(item.frame.size.height * scale);
                [SCScreenshotManager captureImageWithFilter:filter configuration:config completionHandler:^(CGImageRef image, NSError *err) {
                    if (!image) { NSLog(@"Lab capture: %@", err); return; }
                    NSBitmapImageRep *rep = [[NSBitmapImageRep alloc] initWithCGImage:image];
                    NSData *data = [rep representationUsingType:NSBitmapImageFileTypePNG properties:@{}];
                    if (![data writeToFile:file options:NSDataWritingWithoutOverwriting error:NULL]) NSLog(@"Lab capture not saved");
                }];
                return;
            }
            NSLog(@"Lab capture: own window unavailable %@", error);
        }];
    }
}

// Fixed local --drive checks. Events stay inside the app. No system event tap
// or global event posting. The pointer sequence is for the local pad only.
void axcv_drive(void *handle, int step) {
    AxcvView *v = (__bridge AxcvView *)handle;
    // Local fixture only, no global input or synthetic OS gesture.
    if (step >= 24 && step <= 26) {
        double sign = step == 25 ? -1 : 1;
        [v pageMagnification:0 phase:NSEventPhaseBegan];
        [v pageMagnification:sign * .06 phase:NSEventPhaseChanged];
        if (step != 26) [v pageMagnification:sign * .07 phase:NSEventPhaseChanged];
        [v pageMagnification:0 phase:step == 26 ? NSEventPhaseCancelled : NSEventPhaseEnded];
        return;
    }
    if (step >= 27 && step <= 36) {
        // Only this fixture view. A background window cannot take keyboard input.
        NSWindow *w = v.window;
        if (!v.secondary || !w) return;
        if (step != 30 && step != 31 && w.isKeyWindow) [w makeFirstResponder:v];
        if (step == 30 || step == 31) {
            NSString *chars = step == 30 ? @"a" : @"b";
            for (int down = 1; down >= 0; down--) {
                if (!w.isKeyWindow || w.firstResponder != v) return;
                NSEvent *event = [NSEvent keyEventWithType:down ? NSEventTypeKeyDown : NSEventTypeKeyUp
                    location:NSZeroPoint modifierFlags:0 timestamp:NSProcessInfo.processInfo.systemUptime
                    windowNumber:w.windowNumber context:nil characters:chars charactersIgnoringModifiers:chars
                    isARepeat:NO keyCode:step == 30 ? 0 : 11];
                if (down) [v keyDown:event]; else [v keyUp:event];
            }
            return;
        }
        NSRect b = v.secondary.clip.frame;
        NSPoint pos = NSMakePoint(134,140);
        if (step == 28) pos = NSMakePoint(b.origin.x + 134, b.origin.y + 140);
        if (step == 29 || step == 32) {
            if (v.stacked) pos.y = b.origin.y - 3;
            else pos.x = b.origin.x - 3;
        }
        // Click the grip, move the active page to the top or right, or cancel.
        if (step >= 33) pos = NSMakePoint(CGRectGetMidX(v.grip.frame),CGRectGetMidY(v.grip.frame));
        NSPoint end = pos;
        if (step == 29) {
            if (v.stacked) end.y = 3 + .38 * (v.bounds.size.height - 6);
            else end.x = 3 + .38 * (v.bounds.size.width - 6);
        }
        if (step == 34) end = NSMakePoint(NSMidX(v.bounds), 65);
        if (step == 35) end = NSMakePoint(NSMaxX(v.bounds)-65, NSMidY(v.bounds));
        if (step == 36) end = NSMakePoint(NSMidX(v.bounds), NSMidY(v.bounds));
        NSEventType types[] = {NSEventTypeLeftMouseDown, NSEventTypeLeftMouseDragged, NSEventTypeLeftMouseUp};
        for (int i = 0; i < 3; i++) {
            if (i == 1 && step != 29 && step < 34) continue;
            NSPoint point = [v convertPoint:i ? end : pos toView:nil];
            NSEvent *event = [NSEvent mouseEventWithType:types[i] location:point modifierFlags:0
                timestamp:NSProcessInfo.processInfo.systemUptime windowNumber:w.windowNumber context:nil
                eventNumber:step clickCount:step == 32 ? 2 : 1 pressure:0];
            if (i == 0) [v mouseDown:event];
            else if (i == 1) [v mouseDragged:event];
            else [v mouseUp:event];
        }
        return;
    }
    NSWindow *w = NSApp.keyWindow;
    if (!w || !NSApp.active) return;
    if (step == 0 || step == 13 || step == 14) {
        NSString *chars = step == 0 ? @"b" : [NSString stringWithFormat:@"%C", (unichar)(step == 13 ? NSLeftArrowFunctionKey : NSRightArrowFunctionKey)];
        for (int down = 1; down >= 0; down--) {
            NSEvent *key = [NSEvent keyEventWithType:down ? NSEventTypeKeyDown : NSEventTypeKeyUp
                location:NSZeroPoint modifierFlags:NSEventModifierFlagCommand timestamp:NSProcessInfo.processInfo.systemUptime
                windowNumber:w.windowNumber context:nil characters:chars charactersIgnoringModifiers:chars isARepeat:NO keyCode:(step == 0 ? 11 : step == 13 ? 123 : 124)];
            [NSApp postEvent:key atStart:NO];
        }
        return;
    }
    if (step == 16 || step == 19 || step == 20) {
        CGFloat x = step == 19 ? (w.styleMask & NSWindowStyleMaskFullScreen ? 30 : 102)
                              : step == 16 ? 25 : 218;
        NSPoint p = NSMakePoint(x, w.contentView.bounds.size.height - (step == 19 ? 20 : 104));
        for (int down = 1; down >= 0; down--) {
            [NSApp postEvent:[NSEvent mouseEventWithType:down ? NSEventTypeLeftMouseDown : NSEventTypeLeftMouseUp
                location:p modifierFlags:0 timestamp:NSProcessInfo.processInfo.systemUptime windowNumber:w.windowNumber
                context:nil eventNumber:step clickCount:1 pressure:down] atStart:NO];
        }
        return;
    }
    if (v.window != w) return;
    if (step >= 21 && step <= 23) {
        // Page, link and editable field. The OS dispatches the down/up pair to the hit view.
        NSPoint point = step == 21 ? NSMakePoint(460, 340) : NSMakePoint(130, step == 22 ? 110 : 190);
        NSPoint p = [v convertPoint:point toView:nil];
        for (int down = 1; down >= 0; down--) {
            [NSApp postEvent:[NSEvent mouseEventWithType:down ? NSEventTypeRightMouseDown : NSEventTypeRightMouseUp
                location:p modifierFlags:0 timestamp:NSProcessInfo.processInfo.systemUptime windowNumber:w.windowNumber
                context:nil eventNumber:step clickCount:1 pressure:down] atStart:NO];
        }
        return;
    }
    if (step >= 9 && step <= 12) {
        // Fixed centres of the Preview toolbar and gear in the isolated lab.
        NSPoint p = step == 12 ? NSMakePoint(24, 26) : NSMakePoint(156 + (step - 9) * 34, w.contentView.bounds.size.height - 20);
        for (int down = 1; down >= 0; down--) {
            [NSApp postEvent:[NSEvent mouseEventWithType:down ? NSEventTypeLeftMouseDown : NSEventTypeLeftMouseUp
                location:p modifierFlags:0 timestamp:NSProcessInfo.processInfo.systemUptime windowNumber:w.windowNumber
                context:nil eventNumber:step clickCount:1 pressure:down] atStart:NO];
        }
        return;
    }
    if (step < 1 || step > 8) return;
    if (step == 8) {
        [NSApp postEvent:[NSEvent mouseEventWithType:NSEventTypeMouseMoved location:NSMakePoint(2, 300)
            modifierFlags:0 timestamp:NSProcessInfo.processInfo.systemUptime windowNumber:w.windowNumber
            context:nil eventNumber:8 clickCount:0 pressure:0] atStart:NO];
        return;
    }
    NSPoint pos = [v convertPoint:NSMakePoint(220 + step * 30, 320) toView:nil];
    if (step == 7) {
        CGEventRef wheel = CGEventCreateScrollWheelEvent(NULL, kCGScrollEventUnitPixel, 1, -140);
        if (!wheel) return;
        // A constructed CGEvent has screen coordinates and no NSWindow. Use
        // the intended local point instead of treating it as window-relative.
        [v scrollWheel:[NSEvent eventWithCGEvent:wheel] atPoint:NSMakePoint(400, 320)];
        CFRelease(wheel);
        return;
    }
    NSEventType types[] = {0, NSEventTypeMouseMoved, NSEventTypeMouseMoved, NSEventTypeLeftMouseDown,
                           NSEventTypeLeftMouseDragged, NSEventTypeLeftMouseUp, NSEventTypeMouseMoved};
    NSEvent *e = [NSEvent mouseEventWithType:types[step] location:pos modifierFlags:0
        timestamp:NSProcessInfo.processInfo.systemUptime windowNumber:w.windowNumber context:nil
        eventNumber:step clickCount:(step == 3 || step == 5) ? 1 : 0 pressure:0];
    switch (types[step]) {
        case NSEventTypeLeftMouseDown: [v mouseDown:e]; break;
        case NSEventTypeLeftMouseDragged: [v mouseDragged:e]; break;
        case NSEventTypeLeftMouseUp: [v mouseUp:e]; break;
        default: [v mouseMoved:e]; break;
    }
}

// The window's traffic lights: hidden while the page fills the window (sidebar collapsed).
void axcv_set_window_buttons_hidden(void *handle, int hidden) {
    AxcvView *view = (__bridge AxcvView *)handle;
    NSWindow *window = view.window;
    if (!window) return;
    for (NSWindowButton b = NSWindowCloseButton; b <= NSWindowZoomButton; b++) [window standardWindowButton:b].hidden = hidden != 0;
}

// System Settings > Accessibility > Display > Reduce motion.
int axcv_reduce_motion(void) { return NSWorkspace.sharedWorkspace.accessibilityDisplayShouldReduceMotion ? 1 : 0; }

void axcv_set_label(void *handle, const char *label) {
    AxcvView *view = (__bridge AxcvView *)handle;
    view.axLabel = [NSString stringWithUTF8String:label] ?: @"Page";
}

int axcv_remote_available(void) {
    Class cls = host_class();
    if (!cls || !NSClassFromString(@"CAContext")) return 0;
    CALayer *host = [cls new];
    SEL set = NSSelectorFromString(@"setContextId:"), get = NSSelectorFromString(@"contextId");
    if (![host respondsToSelector:set] || ![host respondsToSelector:get]) return 0;
    ((void (*)(id, SEL, uint32_t))objc_msgSend)(host, set, 0x5a17);
    return ((uint32_t (*)(id, SEL))objc_msgSend)(host, get) == 0x5a17;
}

static CGImageRef make_image(AxcvImage image) {
    if (!image.pixels || !image.width || !image.height) return NULL;
    CGColorSpaceRef srgb = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
    CFDataRef data = CFDataCreate(NULL, (const UInt8 *)image.pixels, (CFIndex)image.width * image.height * 4);
    CGDataProviderRef provider = CGDataProviderCreateWithCFData(data);
    CGImageRef out = CGImageCreate(image.width, image.height, 8, 32, image.width * 4, srgb,
                                   kCGBitmapByteOrder32Little | kCGImageAlphaPremultipliedFirst, provider, NULL, false,
                                   kCGRenderingIntentDefault);
    CGDataProviderRelease(provider);
    CFRelease(data);
    CGColorSpaceRelease(srgb);
    return out;
}

static void set_surface(CALayer *layer, IOSurfaceRef surface, uint32_t pw, uint32_t ph, double x, double y,
                        double scale) {
    if (!surface) {
        layer.contents = nil;
        layer.hidden = YES;
        return;
    }
    double sw = (double)IOSurfaceGetWidth(surface), sh = (double)IOSurfaceGetHeight(surface);
    uint32_t w = MIN(pw, (uint32_t)sw), h = MIN(ph, (uint32_t)sh);
    layer.contents = (__bridge id)surface;
    layer.contentsRect = CGRectMake(0, 0, w / sw, h / sh);
    layer.contentsScale = scale;
    layer.frame = CGRectMake(x, y, w / scale, h / scale);
    layer.hidden = NO;
}

static void apply_pane(AxcvPane *view, const AxcvScene *s, CGFloat x, CGFloat y) {
    view.clip.frame = CGRectMake(x, y, s->cw, s->ch);
    set_surface(view.content, s->content, s->content_w, s->content_h, 0, 0, s->scale);
    set_surface(view.popup, s->popup, s->popup_w, s->popup_h, s->popup_x, s->popup_y, s->scale);
    if (view.remote) {
        SEL set = NSSelectorFromString(@"setContextId:");
        if (s->remote) {
            ((void (*)(id, SEL, uint32_t))objc_msgSend)(view.remote, set, s->remote);
            uint32_t rw = s->remote_w ? MIN(s->remote_w, s->cw) : s->cw, rh = s->remote_h ? MIN(s->remote_h, s->ch) : s->ch;
            view.remoteClip.frame = CGRectMake(0, 0, rw, rh);
            view.remote.frame = CGRectMake(0, 0, s->cw, s->ch);
            view.remote.hidden = NO;
        } else {
            view.remote.hidden = YES;
            ((void (*)(id, SEL, uint32_t))objc_msgSend)(view.remote, set, 0);
        }
    }
    CGImageRef cover = make_image(s->cover);
    view.cover.contents = (__bridge id)cover;
    view.cover.contentsScale = s->scale;
    view.cover.frame = CGRectMake(0, 0, s->cw, s->ch);
    view.cover.hidden = cover == NULL;
    if (cover) CGImageRelease(cover);
}

// Two independently clipped sources, including their transition covers and
// popups. Presentation is acknowledged by the enclosing view's display link.
void axcv_commit(void *handle, const AxcvScene *s, const AxcvScene *other, uint32_t x, uint32_t y) {
    @autoreleasepool {
        AxcvView *view = (__bridge AxcvView *)handle;
        [CATransaction begin];
        [CATransaction setDisableActions:YES];
        BOOL dividerMoved = (other != NULL) != (view.secondary != nil) ||
            (other && (!CGPointEqualToPoint(view.secondary.clip.frame.origin, CGPointMake(x,y))
                || CGRectGetWidth(view.primary.clip.frame) != s->cw || CGRectGetHeight(view.primary.clip.frame) != s->ch));
        view.stacked = y > 0;
        view.viewport.borderWidth = other ? 0 : MIN(1.,view.viewport.cornerRadius/10.);
        view.primary.clip.cornerRadius = other ? 9 : 0;
        if (other) {
            if (!view.secondary) {
                view.secondary = [AxcvPane new];
                view.secondary.cover.backgroundColor = view.primary.cover.backgroundColor;
                [view.viewport addSublayer:view.secondary.clip];
            }
            view.secondary.clip.cornerRadius = 9;
            apply_pane(view.secondary, other, x, y);
        } else if (view.secondary) {
            [view.secondary.clip removeFromSuperlayer];
            view.secondary = nil;
        }
        apply_pane(view.primary, s, 0, 0);
        if (dividerMoved) [view layoutGrip];
        if (dividerMoved) [view.window invalidateCursorRectsForView:view];
        [CATransaction commit];
        [CATransaction flush];
        view.committed = s->txn;
        view.link.paused = NO;
        // Not in a window yet (or the window is off screen): nothing ticks, so nothing is
        // ever reported shown and the cover stays up. That is the safe side of I3.
    }
}

uint64_t axcv_shown(void *handle) {
    AxcvView *view = (__bridge AxcvView *)handle;
    return view.shown;
}

uint64_t axcv_ticks(void *handle) {
    AxcvView *view = (__bridge AxcvView *)handle;
    return view.ticks;
}

int axcv_in_use(IOSurfaceRef surface) { return surface && IOSurfaceIsInUse(surface) ? 1 : 0; }

void axcv_reset(void *handle) {
    @autoreleasepool {
        AxcvView *view = (__bridge AxcvView *)handle;
        [CATransaction begin];
        [CATransaction setDisableActions:YES];
        for (AxcvPane *pane in view.secondary ? @[view.primary, view.secondary] : @[view.primary]) {
            pane.content.contents = nil;
            pane.content.hidden = YES;
            pane.popup.contents = nil;
            pane.popup.hidden = YES;
            pane.remote.hidden = YES;
            // Fail closed: until the next scene, the cover (grey, no contents) is up.
            pane.cover.contents = nil;
            pane.cover.hidden = NO;
        }
        [CATransaction commit];
        [CATransaction flush];
    }
}

// NSScreen's maximum refresh rate of the main screen (for the dropped-frame count).
int axcv_max_fps(void) {
    NSScreen *screen = NSScreen.mainScreen;
    return screen ? (int)screen.maximumFramesPerSecond : 60;
}

// Bits: 1 the view is first responder of the key window (the page has keyboard focus),
// 2 the application is active.
uint32_t axcv_state(void *handle) {
    AxcvView *view = (__bridge AxcvView *)handle;
    NSWindow *w = view.window;
    BOOL first = axcv_page_has_keyboard(w && w.firstResponder == view, w && w.isKeyWindow, view.palette, NSApp.isActive);
    return (first ? 1 : 0) | (NSApp.isActive ? 2 : 0);
}

// Where the content's top left is on screen (AppKit global coordinates, y up) and its
// display. 0 when the view is in no window.
int axcv_screen_origin(void *handle, double *x, double *y, uint32_t *display) {
    AxcvView *view = (__bridge AxcvView *)handle;
    if (!view.window) return 0;
    NSRect r = [view.window convertRectToScreen:[view convertRect:view.bounds toView:nil]];
    *x = NSMinX(r);
    *y = NSMaxY(r);
    NSNumber *number = view.window.screen.deviceDescription[@"NSScreenNumber"];
    *display = number ? number.unsignedIntValue : 0;
    return 1;
}

// Secure keyboard entry (contract §11): on while the page's focused field is a password field
// and the page has focus in the active app. Paired: one Enable per view at most.
void axcv_set_secure(void *handle, int on) {
    AxcvView *view = (__bridge AxcvView *)handle;
    if (view.secure == (on != 0)) return;
    view.secure = on != 0;
    if (on) EnableSecureEventInput(); else DisableSecureEventInput();
}

int axcv_secure(void *handle) { return ((__bridge AxcvView *)handle).secure ? 1 : 0; }

// The page's focused field: mode (0 none, 2 password, other: text), caret in view px.
void axcv_set_text_input(void *handle, uint32_t mode, double x, double y, double w, double h, int composing) {
    AxcvView *view = (__bridge AxcvView *)handle;
    BOOL wasIme = view.textMode != 0 && view.textMode != 2;
    view.textMode = mode;
    view.caret = NSMakeRect(x, y, MAX(w, 1), MAX(h, 1));
    view.composing = composing != 0;
    BOOL ime = mode != 0 && mode != 2;
    // Leaving a field (or entering a password field) ends a composition in the input method.
    if (wasIme && !ime && view.marked.length) {
        view.marked = nil;
        [view.inputContext discardMarkedText];
    }
    if (ime) [view.inputContext invalidateCharacterCoordinates];
}

// The route changed during a composition (a tab switch, a commit), or the page lost the
// keyboard: the marked text is dropped here and the input method told to forget it, so the
// next key starts afresh; the compositor ends the composition on the page it began on
// (IME_FINISH).
int axcv_end_composition(void *handle) {
    AxcvView *view = (__bridge AxcvView *)handle;
    return [view endComposition] ? 1 : 0;
}

// The route changed (a switch, a commit): keys whose press the input method got belong to
// the old route; their repeats are no longer handed to it.
void axcv_forget_presses(void *handle) {
    AxcvView *view = (__bridge AxcvView *)handle;
    [view.imePressed removeAllIndexes];
}
