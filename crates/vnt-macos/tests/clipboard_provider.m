// Standalone native regression test; does not capture pixels or request permissions.
#import "../native.m"
#include <assert.h>

typedef struct { unsigned fetches, destroyed; bool valid; } FileTest;
static char *testFetch(void *raw) { ((FileTest *)raw)->fetches++; return strdup("[\"/tmp/vnt-test-one\",\"/tmp/vnt-test-two\"]"); }
static bool testValid(void *raw) { return ((FileTest *)raw)->valid; }
static void testDestroy(void *raw) { ((FileTest *)raw)->destroyed++; }
static void testFree(char *raw) { free(raw); }
static void fileClipboard(void) {
    NSPasteboard *board = [NSPasteboard pasteboardWithUniqueName];
    FileTest state = {0,0,true};
    @autoreleasepool {
        assert(vnt_clipboard_files(board.name.UTF8String, "[\"one\",\"two\"]", (uint32_t)board.changeCount, &state, testFetch, testFree, testValid, testDestroy));
        assert(state.fetches == 0);
        NSArray<NSPasteboardItem *> *items = board.pasteboardItems;
        assert(items.count == 2);
        assert([[items[0] stringForType:@"com.vnt.remote.origin"] isEqualToString:@"vnt"]);
        assert([[items[0] stringForType:NSPasteboardTypeFileURL] isEqualToString:@"file:///tmp/vnt-test-one"]);
        assert([[items[1] stringForType:NSPasteboardTypeFileURL] isEqualToString:@"file:///tmp/vnt-test-two"]);
        assert(state.fetches == 2); // Rust caches both files behind this callback.
    }
    // AppKit has fulfilled every promise, but Finder still needs to open the URLs.
    NSDate *read = [NSDate dateWithTimeIntervalSinceNow:0.25];
    while (read.timeIntervalSinceNow > 0) [NSRunLoop.currentRunLoop runMode:NSDefaultRunLoopMode beforeDate:[NSDate dateWithTimeIntervalSinceNow:0.02]];
    assert(state.destroyed == 0);
    [board clearContents];
    // Provider disposal must release Rust ownership, including failed publications.
    NSDate *end = [NSDate dateWithTimeIntervalSinceNow:1];
    while (!state.destroyed && end.timeIntervalSinceNow > 0) [NSRunLoop.currentRunLoop runMode:NSDefaultRunLoopMode beforeDate:[NSDate dateWithTimeIntervalSinceNow:0.02]];
    assert(state.destroyed == 1);
    [board releaseGlobally];
    FileTest stale={0,0,true};
    @autoreleasepool {
        NSPasteboard *other=[NSPasteboard pasteboardWithUniqueName];
        assert(!vnt_clipboard_files(other.name.UTF8String,"[\"one\"]",(uint32_t)other.changeCount+1,&stale,testFetch,testFree,testValid,testDestroy));
        [other releaseGlobally];
    }
    assert(stale.fetches == 0 && stale.destroyed == 1);
}
int main(void) {
    @autoreleasepool {
        fileClipboard();
    }
    return 0;
}
