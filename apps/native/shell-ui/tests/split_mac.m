// Detached AppKit view. No NSWindow, display capture, synthetic system input or live engine.
#import "../src/mac/content_view.m"

static unsigned presses;
static void record(void *ctx, const AxcvEvent *event) {
    AxcvView *view = (__bridge AxcvView *)ctx;
    assert(event->kind == 15 && event->code == 0);
    assert(event->x == CGRectGetMaxX(view.grip.frame) + 4 && event->y == CGRectGetMinY(view.grip.frame));
    ++presses;
}

int main(void) {
    @autoreleasepool {
        AxcvView *v = [[AxcvView alloc] initWithFrame:NSMakeRect(0, 0, 800, 600)];
        v.sink = record;
        v.sinkCtx = (__bridge void *)v;
        NSArray *original = v.accessibilityChildren;
        assert(!v.splitButton);
        v.primary.clip.frame = CGRectMake(0, 0, 395, 600);
        v.secondary = [AxcvPane new];
        v.secondary.clip.frame = CGRectMake(405, 0, 395, 600);
        [v layoutGrip];
        AxcvSplitButton *button = v.splitButton;
        assert(button && button.isAccessibilityElement && button.accessibilityParent == v);
        assert([button.accessibilityRole isEqual:NSAccessibilityButtonRole]);
        assert([button.accessibilityLabel isEqual:@"Split view options"]);
        assert([v.accessibilityChildren isEqual:[original arrayByAddingObject:button]]);
        assert(NSMidX(button.accessibilityFrameInParentSpace) == 400);
        assert([button accessibilityPerformPress] && presses == 1);
        v.stacked = YES;
        v.primary.clip.frame = CGRectMake(0, 0, 800, 295);
        v.secondary.clip.frame = CGRectMake(0, 305, 800, 295);
        [v layoutGrip];
        assert(v.splitButton == button && NSMidY(button.accessibilityFrameInParentSpace) == 300);
        assert([button accessibilityPerformPress] && presses == 2);
        v.secondary = nil;
        [v layoutGrip];
        assert(!v.window && [v.accessibilityChildren isEqual:original]);
        assert(![button accessibilityPerformPress] && presses == 2);
    }
    puts("PASS detached split button: name, layout, actions and removal");
    return 0;
}
