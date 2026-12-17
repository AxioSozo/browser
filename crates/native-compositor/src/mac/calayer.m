// The macOS compositor backend: one CALayer tree per window.
//
//   root (geometryFlipped, white)
//   ├── chrome      CGImage of the chrome slot (address line, origin chip)
//   └── clip        the content rectangle, masksToBounds
//       ├── content IOSurface of the selected tab's frame, as layer contents (no copy)
//       ├── popup   IOSurface of its popup
//       ├── remote  CALayerHost of a remote-layer host's context id
//       └── cover   CGImage of the cover or panel, above everything in the clip
//
// Every scene is one CATransaction with implicit animations disabled, committed and
// flushed before axc_commit returns (contract §17a: the cover is with the render server
// before commit_ack). Offscreen mode renders the tree with CARenderer into a Metal
// texture and reads it back; window mode shows it in an NSWindow (not run headless).
//
// CALayerHost is private API: axc_remote_selftest checks it exists and keeps a context id,
// and the compositor refuses remote-layer engines when it does not (fail closed).

#import <Foundation/Foundation.h>
#import <QuartzCore/QuartzCore.h>
#import <Metal/Metal.h>
#import <IOSurface/IOSurface.h>
#import <AppKit/AppKit.h>
#import <objc/message.h>

typedef struct {
    const uint32_t *pixels;  // BGRA, premultiplied, row-major
    uint32_t width, height;  // physical px
} AxcImage;

typedef struct {
    uint64_t txn;
    uint32_t width, height;  // logical px
    double scale;
    AxcImage chrome;
    uint32_t chrome_height;  // logical
    uint32_t cx, cy, cw, ch; // content rect, logical
    IOSurfaceRef content;
    uint32_t content_w, content_h;  // physical px painted
    IOSurfaceRef popup;
    int32_t popup_x, popup_y;       // logical, relative to the content rect
    uint32_t popup_w, popup_h;      // physical px painted
    uint32_t remote;                // context id, 0: none
    uint32_t remote_w, remote_h;    // logical: how much of the remote layer shows (§17a.1 resize
                                    // hold: never more than the host confirmed); 0: the content rect
    AxcImage cover;                 // pixels NULL: uncovered
} AxcScene;

@interface AxcCompositor : NSObject
@property(strong) CALayer *root, *chrome, *clip, *content, *popup, *remoteClip, *remote, *cover;
@property(strong) id<MTLDevice> device;
@property(strong) id<MTLCommandQueue> queue;
@property(strong) id<MTLTexture> texture;
@property(strong) CARenderer *renderer;
@property(strong) NSWindow *window;
@property uint32_t pw, ph;
@property double scale;
@property uint64_t committed;
@property uint64_t shown;  // atomic (the default)
@property uint64_t committedAtLastTick;
@property double shownAt;  // CACurrentMediaTime of the frame that showed `shown`
@property(strong) CADisplayLink *link;
@end

@implementation AxcCompositor
// Window mode: the display link fires once per refresh of the window's display. A
// transaction committed before the previous tick is on screen at this tick's frame.
- (void)tick:(CADisplayLink *)link {
    if (self.committedAtLastTick > self.shown) {
        self.shown = self.committedAtLastTick;
        self.shownAt = link.timestamp;
    }
    self.committedAtLastTick = self.committed;
}
@end

static Class host_class(void) {
    return NSClassFromString(@"CALayerHost");
}

int axc_remote_selftest(char *err, size_t len) {
    @autoreleasepool {
        Class cls = host_class();
        const char *why = NULL;
        if (!cls) {
            why = "CALayerHost missing";
        } else if (!NSClassFromString(@"CAContext")) {
            why = "CAContext missing";
        } else {
            CALayer *host = [cls new];
            SEL set = NSSelectorFromString(@"setContextId:");
            SEL get = NSSelectorFromString(@"contextId");
            if (![host isKindOfClass:[CALayer class]] || ![host respondsToSelector:set] || ![host respondsToSelector:get]) {
                why = "CALayerHost has no contextId";
            } else {
                ((void (*)(id, SEL, uint32_t))objc_msgSend)(host, set, 0x5a17);
                uint32_t back = ((uint32_t (*)(id, SEL))objc_msgSend)(host, get);
                if (back != 0x5a17) why = "CALayerHost did not keep its context id";
            }
        }
        if (why) {
            snprintf(err, len, "private_api_missing: %s", why);
            return 1;
        }
        return 0;
    }
}

static CGImageRef make_image(AxcImage image) {
    if (!image.pixels || !image.width || !image.height) return NULL;
    CGColorSpaceRef srgb = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
    CFDataRef data = CFDataCreate(NULL, (const UInt8 *)image.pixels, (CFIndex)image.width * image.height * 4);
    CGDataProviderRef provider = CGDataProviderCreateWithCFData(data);
    CGImageRef out = CGImageCreate(image.width, image.height, 8, 32, image.width * 4, srgb,
                                   kCGBitmapByteOrder32Little | kCGImageAlphaPremultipliedFirst, provider, NULL,
                                   false, kCGRenderingIntentDefault);
    CGDataProviderRelease(provider);
    CFRelease(data);
    CGColorSpaceRelease(srgb);
    return out;
}

static CALayer *plain_layer(void) {
    CALayer *layer = [CALayer layer];
    layer.anchorPoint = CGPointZero;
    layer.contentsGravity = kCAGravityResize;
    layer.hidden = YES;
    // Never smooth a frame: it is shown at its own pixel size (§8).
    layer.magnificationFilter = kCAFilterNearest;
    layer.minificationFilter = kCAFilterNearest;
    return layer;
}

static void build_tree(AxcCompositor *c) {
    c.root = [CALayer layer];
    c.root.anchorPoint = CGPointZero;
    c.root.geometryFlipped = YES;
    c.root.backgroundColor = CGColorGetConstantColor(kCGColorWhite);
    c.chrome = plain_layer();
    c.clip = [CALayer layer];
    c.clip.anchorPoint = CGPointZero;
    c.clip.masksToBounds = YES;
    c.content = plain_layer();
    c.popup = plain_layer();
    Class cls = host_class();
    c.remote = cls ? [cls new] : nil;
    if (c.remote) {
        c.remote.anchorPoint = CGPointZero;
        c.remote.hidden = YES;
    }
    // The remote layer shows only the size its host confirmed; the rest of the content
    // rectangle is the window's background until the host drew at the new size.
    c.remoteClip = [CALayer layer];
    c.remoteClip.anchorPoint = CGPointZero;
    c.remoteClip.masksToBounds = YES;
    c.cover = plain_layer();
    [c.root addSublayer:c.chrome];
    [c.root addSublayer:c.clip];
    [c.clip addSublayer:c.content];
    [c.clip addSublayer:c.popup];
    [c.clip addSublayer:c.remoteClip];
    if (c.remote) [c.remoteClip addSublayer:c.remote];
    [c.clip addSublayer:c.cover];
}

static void make_target(AxcCompositor *c, uint32_t pw, uint32_t ph) {
    c.pw = pw;
    c.ph = ph;
    MTLTextureDescriptor *d = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatBGRA8Unorm
                                                                                  width:pw height:ph mipmapped:NO];
    d.usage = MTLTextureUsageRenderTarget | MTLTextureUsageShaderRead;
    d.storageMode = MTLStorageModeShared;  // Apple silicon: CPU-readable after the GPU finishes
    c.texture = [c.device newTextureWithDescriptor:d];
    CGColorSpaceRef srgb = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
    NSDictionary *options = @{kCARendererColorSpace : (__bridge id)srgb, kCARendererMetalCommandQueue : c.queue};
    c.renderer = [CARenderer rendererWithMTLTexture:c.texture options:options];
    CGColorSpaceRelease(srgb);
    c.renderer.layer = c.root;
    c.renderer.bounds = CGRectMake(0, 0, pw, ph);
}

// offscreen != 0: render with CARenderer (headless). Otherwise an NSWindow; the caller is
// on the main thread with NSApplication running (not run in CI).
void *axc_create(uint32_t width, uint32_t height, double scale, int offscreen) {
    @autoreleasepool {
        AxcCompositor *c = [AxcCompositor new];
        c.scale = scale;
        [CATransaction begin];
        [CATransaction setDisableActions:YES];
        build_tree(c);
        [CATransaction commit];
        if (offscreen) {
            c.device = MTLCreateSystemDefaultDevice();
            if (!c.device) return NULL;
            c.queue = [c.device newCommandQueue];
            make_target(c, (uint32_t)ceil(width * scale), (uint32_t)ceil(height * scale));
        } else {
            NSRect frame = NSMakeRect(120, 120, width, height);
            c.window = [[NSWindow alloc] initWithContentRect:frame
                                                   styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskClosable |
                                                             NSWindowStyleMaskResizable | NSWindowStyleMaskMiniaturizable
                                                     backing:NSBackingStoreBuffered
                                                       defer:NO];
            c.window.releasedWhenClosed = NO;
            c.window.title = @"AxioSozo Native";
            NSView *view = c.window.contentView;
            view.wantsLayer = YES;
            [view.layer addSublayer:c.root];
            [c.window makeKeyAndOrderFront:nil];
            c.link = [view displayLinkWithTarget:c selector:@selector(tick:)];
            [c.link addToRunLoop:[NSRunLoop mainRunLoop] forMode:NSRunLoopCommonModes];
        }
        return (__bridge_retained void *)c;
    }
}

// Window mode: the application, once, on the main thread.
void axc_app_init(void) {
    @autoreleasepool {
        [NSApplication sharedApplication];
        [NSApp setActivationPolicy:NSApplicationActivationPolicyRegular];
        [NSApp finishLaunching];
        [NSApp activate];
    }
}

// Window mode: handles pending events for up to `seconds` (display-link ticks run here).
// Returns 0 once the window was closed.
int axc_pump(void *handle, double seconds) {
    @autoreleasepool {
        AxcCompositor *c = (__bridge AxcCompositor *)handle;
        NSDate *until = [NSDate dateWithTimeIntervalSinceNow:seconds];
        for (;;) {
            NSEvent *event = [NSApp nextEventMatchingMask:NSEventMaskAny untilDate:until inMode:NSDefaultRunLoopMode dequeue:YES];
            if (!event) break;
            [NSApp sendEvent:event];
            until = [NSDate distantPast];
        }
        return c.window.isVisible ? 1 : 0;
    }
}

void axc_destroy(void *handle) {
    @autoreleasepool {
        AxcCompositor *c = (__bridge_transfer AxcCompositor *)handle;
        [c.link invalidate];
        c.link = nil;
        [CATransaction begin];
        [CATransaction setDisableActions:YES];
        c.content.contents = nil;
        c.popup.contents = nil;
        [c.root removeFromSuperlayer];
        [CATransaction commit];
        [CATransaction flush];
        [c.window close];
        c.window = nil;
    }
}

static void place(CALayer *layer, double x, double y, double w, double h) {
    layer.frame = CGRectMake(x, y, w, h);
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
    // Only the painted part, at its own pixel size: never stretched (§8).
    layer.contentsRect = CGRectMake(0, 0, w / sw, h / sh);
    layer.contentsScale = scale;
    place(layer, x, y, w / scale, h / scale);
    layer.hidden = NO;
}

void axc_commit(void *handle, const AxcScene *s) {
    @autoreleasepool {
        AxcCompositor *c = (__bridge AxcCompositor *)handle;
        [CATransaction begin];
        [CATransaction setDisableActions:YES];
        if (c.window) {
            c.root.frame = c.window.contentView.bounds;
        } else {
            uint32_t pw = (uint32_t)ceil(s->width * s->scale), ph = (uint32_t)ceil(s->height * s->scale);
            if (pw != c.pw || ph != c.ph) make_target(c, pw, ph);
            // CARenderer draws in its bounds' units (physical px).
            c.root.bounds = CGRectMake(0, 0, s->width, s->height);
            c.root.position = CGPointZero;
            c.root.transform = CATransform3DMakeScale(s->scale, s->scale, 1);
        }
        c.scale = s->scale;
        CGImageRef chrome = make_image(s->chrome);
        c.chrome.contents = (__bridge id)chrome;
        c.chrome.contentsScale = s->scale;
        place(c.chrome, 0, 0, s->width, s->chrome_height);
        c.chrome.hidden = chrome == NULL;
        if (chrome) CGImageRelease(chrome);
        place(c.clip, s->cx, s->cy, s->cw, s->ch);
        set_surface(c.content, s->content, s->content_w, s->content_h, 0, 0, s->scale);
        set_surface(c.popup, s->popup, s->popup_w, s->popup_h, s->popup_x, s->popup_y, s->scale);
        if (c.remote) {
            if (s->remote) {
                ((void (*)(id, SEL, uint32_t))objc_msgSend)(c.remote, NSSelectorFromString(@"setContextId:"), s->remote);
                uint32_t rw = s->remote_w ? MIN(s->remote_w, s->cw) : s->cw, rh = s->remote_h ? MIN(s->remote_h, s->ch) : s->ch;
                place(c.remoteClip, 0, 0, rw, rh);
                place(c.remote, 0, 0, s->cw, s->ch);
                c.remote.hidden = NO;
            } else {
                c.remote.hidden = YES;
                ((void (*)(id, SEL, uint32_t))objc_msgSend)(c.remote, NSSelectorFromString(@"setContextId:"), 0);
            }
        }
        CGImageRef cover = make_image(s->cover);
        c.cover.contents = (__bridge id)cover;
        c.cover.contentsScale = s->scale;
        place(c.cover, 0, 0, s->cw, s->ch);
        c.cover.hidden = cover == NULL;
        if (cover) CGImageRelease(cover);
        [CATransaction commit];
        // With the render server (or the offscreen renderer's model) before we return.
        [CATransaction flush];
        c.committed = s->txn;
    }
}

// Offscreen: renders the committed tree and reads it back into `out` (BGRA, pw*ph).
// Returns the transaction shown, 0 on failure.
uint64_t axc_render(void *handle, uint32_t *out, uint32_t pw, uint32_t ph) {
    @autoreleasepool {
        AxcCompositor *c = (__bridge AxcCompositor *)handle;
        if (!c.renderer || pw != c.pw || ph != c.ph) return 0;
        [c.renderer beginFrameAtTime:CACurrentMediaTime() timeStamp:NULL];
        [c.renderer addUpdateRect:c.renderer.bounds];
        [c.renderer render];
        [c.renderer endFrame];
        id<MTLCommandBuffer> done = [c.queue commandBuffer];
        [done commit];
        [done waitUntilCompleted];
        if (out) {
            [c.texture getBytes:out bytesPerRow:pw * 4 fromRegion:MTLRegionMake2D(0, 0, pw, ph) mipmapLevel:0];
        }
        return c.committed;
    }
}

// Window mode: the transaction the display last showed (set from the display link).
uint64_t axc_shown(void *handle) {
    AxcCompositor *c = (__bridge AxcCompositor *)handle;
    return c.shown;
}

void axc_mark_shown(void *handle) {
    AxcCompositor *c = (__bridge AxcCompositor *)handle;
    c.shown = c.committed;
}

int axc_in_use(IOSurfaceRef surface) {
    return surface && IOSurfaceIsInUse(surface) ? 1 : 0;
}

void axc_reset(void *handle) {
    @autoreleasepool {
        AxcCompositor *c = (__bridge AxcCompositor *)handle;
        [CATransaction begin];
        [CATransaction setDisableActions:YES];
        NSWindow *window = c.window;
        CALayer *parent = c.root.superlayer;
        [c.root removeFromSuperlayer];
        build_tree(c);
        if (parent) [parent addSublayer:c.root];
        if (c.renderer) c.renderer.layer = c.root;
        (void)window;
        [CATransaction commit];
        [CATransaction flush];
    }
}
