// Feed synthetic marked text through the production NSTextInputClient
// callbacks and their UTF-8 sink. No window, keyboard or input source.
#import "../src/mac/content_view.m"

static unsigned failures, seen;
static uint32_t last_kind, start, end;
static NSString *received;

static void record(void *ctx, const AxcvEvent *ev) {
    if (ev->kind != 7 && ev->kind != 8) return;
    ++seen;
    received = [NSString stringWithUTF8String:ev->text];
    start = ev->sel_start;
    end = ev->sel_end;
    last_kind = ev->kind;
}

static void exercise(AxcvView *view, NSString *text, NSRange selection,
                     NSString *expected, NSRange selected) {
    unsigned before = seen;
    NSRange noReplace = NSMakeRange(NSNotFound, 0);
    NSAttributedString *value = [[NSAttributedString alloc] initWithString:text];
    [view setMarkedText:value selectedRange:selection replacementRange:noReplace];
    BOOL marked = seen == before + 1 && last_kind == 7 &&
        [received isEqual:expected] && [view.marked isEqual:expected] &&
        start == selected.location && end == NSMaxRange(selected);
    NSUInteger mark = received.length;
    [view insertText:text replacementRange:noReplace];
    BOOL commit = seen == before + 2 && last_kind == 8 &&
        [received isEqual:expected] && ![view hasMarkedText];
    printf("length=%lu expected=%lu marked=%lu committed=%lu ok=%d\n",
           (unsigned long)text.length, (unsigned long)expected.length,
           (unsigned long)mark, (unsigned long)received.length, marked && commit);
    if (!marked || !commit) ++failures;
}

int main(void) {
    @autoreleasepool {
        AxcvView *v = [[AxcvView alloc] initWithFrame:NSZeroRect];
        v.sink = record;
        NSString *prefix = [@"" stringByPaddingToLength:1023 withString:@"x" startingAtIndex:0];
        NSString *longText = [prefix stringByAppendingString:@"🐟"];
        NSString *exact = [longText substringFromIndex:1];
        exercise(v, longText, NSMakeRange(1025, 0), prefix, NSMakeRange(1023, 0));
        exercise(v, exact, NSMakeRange(1024, 0), exact, NSMakeRange(1024, 0));
        exercise(v, [exact stringByAppendingString:@"x"], NSMakeRange(1022, 3),
                 exact, NSMakeRange(1022, 2));
        exercise(v, @"é界🐟", NSMakeRange(NSNotFound, 0), @"é界🐟", NSMakeRange(4, 0));
        exercise(v, @"a🐟b", NSMakeRange(1, NSUIntegerMax), @"a🐟b", NSMakeRange(1, 3));
        exercise(v, @"a🐟b", NSMakeRange(2, 1), @"a🐟b", NSMakeRange(1, 2));
        if (v.window || seen != 12 || failures) return 1;
    }
    puts("PASS six marked-text and commit pairs in a detached Mac view");
    return 0;
}
