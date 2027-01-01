@import UIKit;
@import WebKit;

// The page fits itself to visualViewport. WebKit also animates the root scroll
// view to reveal the caret, which otherwise moves the entire page twice.
@implementation UIScrollView (PieKeyboard)
- (void)pieKeyboardFrameChanged:(NSNotification *)notification {
    CADisplayLink *frame = [CADisplayLink displayLinkWithTarget:self selector:@selector(pieKeepOrigin:)];
    [frame addToRunLoop:NSRunLoop.mainRunLoop forMode:NSRunLoopCommonModes];
}
- (void)pieKeepOrigin:(CADisplayLink *)frame {
    [frame invalidate];
    if (self.zoomScale != 1 || ![self.layer animationForKey:@"bounds.origin"]) return;
    [self setContentOffset:CGPointZero animated:NO];
    [self.layer removeAnimationForKey:@"bounds.origin"];
}
@end

void pie_webview(WKWebView *view) {
#if __IPHONE_OS_VERSION_MAX_ALLOWED >= 260000
    // Pie draws its own header over the scrolling conversation.
    if (@available(iOS 26.0, *)) view.scrollView.topEdgeEffect.hidden = YES;
#endif
    [NSNotificationCenter.defaultCenter addObserver:view.scrollView
        selector:@selector(pieKeyboardFrameChanged:) name:UIKeyboardWillChangeFrameNotification object:nil];
}

void pie_appearance(WKWebView *view, bool dark) {
    UIWindow *window = view.window;
    window.overrideUserInterfaceStyle = dark ? UIUserInterfaceStyleDark : UIUserInterfaceStyleLight;
    [window.rootViewController setNeedsStatusBarAppearanceUpdate];
}
